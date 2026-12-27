# Progress: Phase Open MVP + Phase Core + LUCID

**Last Updated**: 2026-12-26
**Version**: 1.0 (MVP) + phase-core M1-M8 + LUCID v0.1/v0.1.1 + LUCID `v0.2.0` + LUCID `v0.3.0` + LUCID `v0.3.1` + LUCID `v0.3.2` + LUCID `v0.3.3` + LUCID `v0.3.4` + LUCID `v0.3.5` + LUCID `v0.3.6` + LUCID `v0.3.7` + LUCID `v0.3.8` + LUCID `v0.3.9` + **LUCID `v0.3.10` Stable (`ad59430`)**
**Phase**: **`LUCID v0.3.10` (`ad59430`) is live on GitHub Releases, both web chat gateways and the four home machines. Both Phase Boot mirrors stay live and maintain themselves. `main` is at `4639964` with CI green.**

---

## Major Deliverables

### `LUCID v0.3.10`: Local-Network Model Loading, GPU Order & Web Chat Fixes (`da21d89` → `4639964`, 2026-12-25 → 2026-12-26)

- **Shared models:** slices load over the local network with per-helper, per-range access (`#30`), helpers report "in use" (`#31`), the user sets the GPU order (`#35`), split models use `ngram-simple` drafting (`#34`), draft heads are not offered as models (`#32`), and "thermal limit off" lasts (`#33`).
- **Chat:** follow-up web searches name their subject and stay with one volunteer (`#37`), every chat knows what it is and where it runs (`#39`), Desktop loads MCP tools on demand (`#38`).
- **Release & operations:** Linux bundles start on Debian 12 and Ubuntu 22.04 (`#36`, `#40`); released with 13 assets and deployed everywhere. Gateway connection-error logs no longer include visitor addresses or request headers. See [261226 task record](tasks/2026-12/261226_v0310-release-and-web-chat.md).

### Zero-Touch Phase Boot Ops, Community PRs (`#24`/`#25`/`#26`/`#28`/`#29`) & Tri-Model Hardening (`16bb7d9` → `8cf9eeb`, 2026-12-23 → 2026-12-24)

- **Zero-Touch Phase Boot Mirror Ops (`16bb7d9`, `e533620`):** Synced `scripts/setup-cloud-relay.sh` (`phase-boot-mirror` static user + `0600` `/etc/phase-boot/private/time.pem`, `shellcheck -S error` clean); added `boot/scripts/sign-release.py check-mirrors` + loopback HTTP tests; added daily public-key-only `check-phase-boot-mirrors` job to `.github/workflows/runtime-maintenance.yml` (run `51384279166` green); migrated private keys into macOS Keychain + encrypted iCloud Drive backup (plaintext PEMs scrubbed); installed daily `launchd` auto-maintainer (`net.phasebased.phase-boot-ops`), daily silent-when-healthy Hermes watchdog on `pipx`, and quarterly Calendar failsafe.
- **Community PRs Merged & Tri-Model Hardening (`67911b4` → `8cf9eeb`):** Independently re-audited and squash-merged Scott's 5 rebuilt PRs (`#24` Windows Job Object RPC, `#25` Windows GPU detection & bounded probes, `#26` Apple Silicon standalone memory fit screen, `#28` Identify-triggered DHT re-announcement, `#29` failover error ranking & log sanitization); pointed withdrawn `#27` to GitHub Private Vulnerability Reporting; landed `8cf9eeb` hardening `PeerRepublisher` (off-driver `mpsc::channel(64)` + drop shutdown), `set_local_fit_limit` (`dht_publish_gate` + `request_public_catalog_refresh()`), queued-inbound fit re-check, same-ms `SignedCatalog` tie-breaking (`>=`), `"busy"` word boundaries, bounded `run_bounded_command` pipe drain, and bounded fallback RPC kill wait (**887/887** `lucidd`, **90/90** `phase-net`, **6/6 CI green** on `51524467888`).
- **Website, `llms.txt` & `README.md` Refresh:** Brought `README.md`, `site/pages/index.html`, `site/pages/research.html`, `site/help/install.md`, and `scripts/build_site.py` (`llms.txt` / `llms-full.txt`) up to `v0.3.9`, `llama.cpp b13526`, Intel Mac, full MCP `2026-07-28`, and live Phase Boot US/EU mirrors. See [261224 task record](tasks/2026-12/261224_prs-merged-and-hardening.md).

### `LUCID v0.3.9` Stable Release & Live Phase Boot Production Mirrors (`3ee48af` → `3054b66`, 2026-12-22)

- **Signed & Notarized Cross-Platform `v0.3.9` (`3054b66`):** Includes Mistral 5 Nano (`llama.cpp` `b13526`), `pinned_cluster_models` Keep-Warm, 5-minute pairing clock-skew tolerance, opt-in `"Discover for me"` engine/model auto-discovery, `wasmtime 36.0.25` / `pin-project-lite 0.2.19` security bump (`6ec2027`), Linux HF snapshot/MTP/quorum fixes (`b85a031`), Windows POSIX USB mount validation fix (`3054b66`), and embedded production `PHASE_BOOT_RELEASE_ED25519_PUBKEY`. `CI`, `Website`, and `Release Bundles` (`11/11`) green; **6/6 Apple notarizations** + **4/4 `Notarized Developer ID` staples** (`aarch64` + `x86_64`) published with Azure-signed Windows and Linux `x86_64`/`ARM64` bundles + unified `SHA256SUMS.txt`.
- **Live Phase Boot Production Mirrors & Keys:** Provisioned offline root Ed25519 key (`sha256:4a8681f0…`), 90-day delegated `stable` release key (`sha256:e2b98968…`, valid through `2027-03-23`), and dedicated `/v1/time` key (`sha256:bc320626…`); published DNS A records and deployed isolated `plasmd-boot-mirror.service` + Caddy HTTPS on `https://boot.phasebased.net` and `https://eu.boot.phasebased.net` serving signed generation 1 `v0.3.9` `x86_64` artifacts (`sha256: f513e8d7…`). Live-verified 2-of-2 Ed25519 `/v1/time` quorum (`phase-fetch`), `phase-verify --delegation`, `sign-release.py verify`, and byte-for-byte US/EU parity.
- **Live Gateway Upgrades & Local Install:** Upgraded US East (`chat.phasebased.net`) and EU Frankfurt (`eu.chat.phasebased.net`) web gateways to SHA-256-verified `lucidd 0.3.9` with both relays' `identity.key` preserved byte-for-byte; installed notarized `v0.3.9` locally (`~/Applications/LUCID.app` + `~/.local/bin/lucidd`). See [261222 task record](tasks/2026-12/261222_v039-release-and-live-phase-boot-mirrors.md).

### Opt-In `"Discover for me"` Local Inference Engine & GGUF Model Discovery (`34ce844`, 2026-12-21)

- **Strictly Read-Only Opt-In Discovery (`node_config.rs`, `runtime_manager.rs`, `ollama/mod.rs`, `src-tauri/src/lib.rs`, `api.ts`, `format.ts`, `App.svelte`):** Gated behind `auto_discover_local_models: bool` (default `false`) and a Desktop **Discover for me** button in Models → Text (plus toggle in Settings → General). Respects `OLLAMA_MODELS`, raises `MAX_DISCOVERED_MODELS` `64 → 128`, infers modern quantizations (`MXFP4`, `MXFP4_MOE`, `Q4_K_XL`, `IQ4_NL`, `IQ3_XXS`, `IQ2_XXS`, `Q4_1`, `BF16` before `F16`), and when enabled scans LM Studio `settings.json` custom dirs + loopback status, HuggingFace Hub (`models--*/snapshots/*` with strict intra-repo symlink containment + snapshot dedup + symlinked sibling `mmproj`), `llama.cpp` cache, Jan, GPT4All, and depth-1-only `~/Downloads`, deduplicating by canonical path and reporting detected engines (including Apple Silicon `mlx_lm.server`) without auto-executing unpinned binaries or auto-providing models (**837/837** `lucidd --lib`, **221/221** Desktop Tauri, **262/262** Desktop frontend, `svelte-check` 0/0, `clippy -D warnings` + `cargo fmt --check` clean). See [261221 task record](tasks/2026-12/261221_discover-for-me-engines-models.md).

### `wave-v039-mistral5-keepwarm-pairing` — Mistral 5 Nano (`b13526`), Pinned Keep-Warm & Pairing/Boot Polish (`9815cd7` → `ae9d472`, 2026-12-19)

- **Non-Breaking `llama.cpp` `b13526` Upgrade & Mistral 5 Nano (`8d2ff1c`, `ae9d472`):** Independently verified all 6 upstream `b13526` archives & `ggml-rpc-server` SHA-256s (plus Linux CUDA `libggml-rpc.so` hashes); retained `b12977` legacy clusters as `ready` with strict generation-isolated RPC fingerprints; added `"nemochonk"` / `"Mistral 5 Nano"` Web Gateway support (0 `innerHTML`) and Tor-locked Desktop `"Update Runtime (b12977 → b13526)"` UI.
- **Pinned Keep-Warm (`pinned_cluster_models`) (`9082e3e`, `ae9d472`):** Backward-compatible `node.toml` `pinned_cluster_models` (cap 8), idle-unload & model-switch exemption for pinned provided models (unpinned safe warm-only default preserved), single-flight `watch_pinned_cluster_models` reconciler with exponential backoff (`15s → 30s → 60s → 300s`), `60s` crash-loop retention, atomic non-preempting `SlotQueue::try_acquire_background_idle` yielding to foreground Local/Circle work, zero displacement under `load_gate`, immediate Public Pool catalog refresh on warm, loopback-authenticated `POST /api/lucid/cluster/pin`, Tauri `set_cluster_model_pin`, and Desktop **Keep Warm** switch + `Pinned` badge.
- **Pairing Clock-Skew, Nearby Self-Label, `plasmd --no-mdns` & Boot TUI Polish (`d7d6b1d`, `ae9d472`):** Added `PAIR_GRANT_CLOCK_SKEW_SECS = 300` across `validate_pair_grant`, `validate_descriptor`, `validate_reciprocal`, and `validate_ledger` (`grants` + `received`), surfaced `NearbyPeers.local_label` (`LUCID · XXXX-XXXX`) in Desktop & Boot TUI, wired `ReachabilityConfig.mdns_enabled` to `plasmd serve --no-mdns`, and hardened `phase-console-tui.sh` local-mode consent + brightened EFI header subtitle.
- **Tri-Model Audit & QA (`ae9d472`, 0 new crates):** Cross-reviewed across Codex, Claude, and AGY with all findings fixed and verified (**830/830** `lucidd --lib`, **43/43** `web_gateway`, **86/86** `phase-net`, **11/11** `discover_dht_loopback`, **221/221** Desktop Tauri, **259/259** Desktop frontend + `svelte-check` 0/0, **10/10** `tui-smoke.sh`, **22/22** `smoke-verify.sh`, `clippy -D warnings` + `cargo fmt --check` clean). See [261219 task record](tasks/2026-12/261219_v039-mistral5-keepwarm-pairing-wave.md).

### Phase Boot 2027 Wave & Bare-Metal Lenovo Wi-Fi Proof (`180b62e` → `993e3d2`, 2026-12-14)

- **Physical Bare-Metal Lenovo Wi-Fi Proof & Polish (`180b62e`):** Live-verified full UEFI → Realtek `rtw89_8852be` Wi-Fi TUI → DHCP → automatic DHT → Ed25519 + SHA-256 → RAM `kexec` → Debian 13 → `lucidd 0.3.8 ● ONLINE` → Phase Node Console TUI on physical Lenovo hardware with 0 internal disk writes; added interactive UTC clock recovery, per-attempt `mktemp -d`, `0700` Wi-Fi credential scrub, live `/sys/block/*/stat` write counters, decoupled `SIGN_EPOCH`, and actionable macOS Full Disk Access guidance.
- **Authenticated DHT, Signed UTC Time & Multi-Mirror Failover (`cce4fae`, `870aa57`):** Signed expiring `phase-dht-manifest-v1` DHT records (`sha256(pub)` publisher key IDs) + cold-start Kademlia re-publication; nonce-bound Ed25519 `GET /v1/time` (raw 32-byte seed + RFC 8410 PKCS#8 PEM/DER, `0600`); `phase-discover` signed DHT + `--https-fallback`; `phase-verify` `phase-delegation-v1` + `--min-generation`; `phase-fetch` 2-of-2 distinct-signer `--sync-time` (dedicated cert-date-bypass HTTPS client) + multi-mirror failover; loopback test suite.
- **Offline Root/Delegated Signing, Internet-Default USB & Mirror Hosting (`100c35f`, `870aa57`):** `boot/scripts/sign-release.py`, Internet-default USB seed builder (`usb-internet`) + optional Private Offline embedded mode, PID 1 early RTC floor + Internet-only 2-of-2 signed UTC sync before HTTPS fetch + verified `/run/phase-boot-proof.json` handoff, `phase.mode=private` Wi-Fi isolation, and opt-in `--enable-boot-mirror` in `scripts/setup-cloud-relay.sh`.
- **Portable LUCID Console TUI (`f520fb1`, `870aa57`):** Verified `/run/phase-boot-proof.json` + live `/sys/block/*/stat` write telemetry, `[C]` streaming chat (Public Pool + Trusted Circle), `[J]` Trusted Circle join (spoken code + Nearby 6-digit SAS, RAM-only Connected drop-in), opt-in `[A]` Trusted Circle WASM contribution toggle (default OFF, AC/battery guard, Public Pool forbidden), hardened `[S]` shell gate (`unlock-shell` unless `phase.dev=1`), and `boot/tests/tui-smoke.sh`.
- **Desktop Verified USB Downloader, Reproducible UKI & Refreshed Docs (`5d7a8ad`, `870aa57`):** One-click HTTPS `"Download Latest Verified Boot Image"` (`usb_boot.rs`, `CreateBootUsbModal.svelte`) with SHA-256 + root → `phase-delegation-v1` (`usb-image`, `stable`, `x86_64`) Ed25519 verification + macOS TCC preflight (fail-closed without `PHASE_BOOT_RELEASE_ED25519_PUBKEY`), reproducible Secure Boot UKI builder (`boot/scripts/build-uki.sh` + `make -C boot uki`), and refreshed `boot/docs/ARCHITECTURE.md`, `boot/docs/THREAT-MODEL.md`, and `memory-bank/releases/boot/M7_docs_secureboot.md`.
- **Dual Cross-Model Audit & QA (`870aa57`, 0 new crates):** Audited by Codex ↔ Claude (0 CRITICAL; all 7 unique HIGH + 5 MEDIUM fixed & verified): **300/300** `phase-artifact-server`/`plasm`, **84/84** `phase-net`, **220/220** Desktop Rust, **251/251** Desktop frontend, `svelte-check` 0/0, `clippy -D warnings` + `cargo fmt --check` clean, **22/22** `smoke-verify.sh`, **10/10** `tui-smoke.sh`, **24/24** `sign-release.py --self-test` cross-checked with real `phase-verify --delegation`. See [261214 task record](tasks/2026-12/261214_phase-boot-2027-wave.md).

### Phase Boot Step 3 — Live Dual-Arch EDK2 UEFI, Automatic DHT Discovery, `kexec` → Debian 13 & Verified `lucidd` Compute (`b88818c` → `f135408`, 2026-12-13)

- **Seed, Compact Debian 13 Target OS, `kexec` & `lucidd` (`boot/**`, `b88818c`, `e6b9452`):** Pinned Linux Docker pipelines building **41.73 MiB** (`x86_64`) and **37.32 MiB** (`ARM64`) read-only Debian 13 SquashFS targets (`<120 MiB` cap) embedded in signed target initramfs images with `8.4 MiB` / `8.0 MiB` static musl seeds; VirtIO net + SquashFS/OverlayFS/loop modules in both kernels; supervised unprivileged `lucidd.service` replacing obsolete `plasmd.service`; fail-closed guest RTC checks (`floor >= 1735689600`, `now >= floor`); separate signed Contract B `boot.json` preserving Contract A 100%; live `demo1`, `demo2`, `demo3`, `demo3-uefi`, `check-rtc`, and opt-in `LIVE_CHAT=1` QEMU harnesses.
- **Automatic DHT Discovery (`crates/phase-artifact-server/src/dht.rs`, `crates/plasm/src/bin/phase_discover.rs`, `crates/plasm/src/main.rs`, `ac273d5`, `f135408`):** Repeatable `--bootstrap` (+ `PHASE_BOOTSTRAP_PEERS`), `--local-provider` URL + `LocalOnlyTransport` dial-layer blocking of public IPs before `connect(2)`, independent pinned `tokio::select!` deadline, `found.record.key == key` verification, real Kademlia `publish_kad_record` + half-TTL refresh in `plasmd serve`, honest mDNS reporting, atomic `create_new(true)` `0600` `--dht-addr-file`, `--dht-identity` artifact-tree/symlink/permission checks, and 6 real two-binary loopback DHT tests (0 new crates, Contract A 100% intact).
- **Dual Cross-Model Audit & Live UEFI Proof (`f135408`):** Audited by Codex ↔ Claude (0 Critical; all 3 High + key Medium/Low findings fixed & regression-tested). Live EDK2 UEFI (`systemd-boot`) → seed → DHT discovery → Ed25519 verify → SHA-256 fetch → `kexec` → Debian 13 + RAM overlay → `systemd` → `lucidd 0.3.8` → local WASM `17 + 25 = 42, Receipt verified: true` + live Public Pool chat `answer=42` passed on both `x86_64` (45s) and `ARM64` (66s) with **0 UEFI disk writes** (**279+ Rust tests**, **22/22** `smoke-verify.sh`, `clippy -D warnings`, `cargo fmt --check` green). See [261213 task record](tasks/2026-12/261213_phase-boot-step3-kexec-uefi-dht.md).
- **Bare-Metal GPT UEFI USB Builder, Direct USB Burner & Web Chat Citation Fix (`ea9d1f9`):** Added `--usb` generic Debian 13 `amd64` kernel profile (32 resolved physical NIC/USB-HID/VirtIO modules + `CONFIG_FB_EFI=y`), `LAB_HOST` LAN manifest signing, rootless GPT + FAT32 `ef00` ESP image target (`make -C boot usb-lab`, live-verified under EDK2 UEFI → DHT → `kexec` → Debian 13 with 0 disk writes), cross-platform macOS/Linux direct USB burner (`boot/scripts/write-usb.sh` / `make -C boot burn-usb` with external-physical-only enforcement & post-write SHA-256 readback verification), and linear-time O(N) nested-bracket citation link fix (`[[3]](https://...)`) in `web_gateway.html` (**42/42** `web_gateway` tests).
- **Full Tavily Platform Integration — Web Chat `/extract` + `Verify` Advanced Search & Desktop One-Click MCP Preset (`342b074`):** Upgraded Web Chat Tavily BYOK (`web_gateway.rs`) with `ByokSearchConfig.deep` (`"advanced"` + `max_results: 6` on `Verify`/fact-check turns) and SSRF-safe `POST https://api.tavily.com/extract` fallback for failed explicit HTTPS URL fetches (public-IP check on every target URL + DNS-pinned `api.tavily.com:443`, bounded excerpts, zero BYOK key leakage); added one-click **`+ Tavily MCP`** preset (`https://mcp.tavily.com/mcp/`, Streamable HTTP with OAuth 2.1 / API key support exposing Search, Extract, Crawl, Map, Research) in Desktop `ToolsHubModal.svelte` (**19/19** unit + **42/42** integration `web_gateway` tests, **249/249** Desktop tests, `svelte-check` 0/0, `clippy -D warnings`, `Cargo.lock` untouched). Rolled out live to US East & EU Frankfurt (`identity.key` preserved, `receipt_verified`).
- **Desktop Native `File → Create Boot Image…` Phase Boot USB Creator (`d2cac9c`):** Added native OS menu bar (`File → Create Boot Image…` `CmdOrCtrl+Shift+B`) + in-app menu entry, safe Rust backend (`usb_boot.rs`, 0 new crates: GPT CRC32 + ESP GUID validation, pure-Rust macOS plist / Linux `lsblk` / Windows `Get-Disk` external-only USB filtering, typed short-ID confirmation, one-shot native elevation with TOCTOU size/type re-check and SHA-256 readback + safe eject), and `CreateBootUsbModal.svelte` (**211/211** `src-tauri` tests, **251/251** Desktop frontend tests, `svelte-check` 0/0, `clippy -D warnings`).
- **Circle Routing `:latest` Cache Fast-Path & Activity Monitor Polish (`efef2ce`):** `ModelRegistry::resolve_model_cid` checks cached exact and `:latest` aliases before live DHT lookup (removing ~4.5s `resolving` delay on repeat Trusted Circle peer turns); renamed `Remote Peer` → `Circle Peer`, gated `shard-rpc`/Local GPU edge animations strictly to resolved routes, and clarified `Circle Peer · Streaming/Verified/Error` hub labels (**73/73** `registry` tests, **251/251** Desktop tests, `svelte-check` 0/0, `clippy -D warnings`).
- **Bare-Metal Wi-Fi TUI, RAM `kexec` Handoff, Thunderbolt/10GbE & Live Node Console TUI (`a8d399d` → `2e103e2`):** Fixed macOS `write-usb.sh` escaping + sector-aligned readback (`a8d399d`), fixed bare-metal LCD console priority (`console=ttyS0,115200 console=tty0`, `f03658d` — live-booted on physical Lenovo UEFI hardware), added Thunderbolt/10GbE + broad Wi-Fi drivers (**94** resolved modules) and pinned SHA-256 `non-free-firmware` (`373c085`, `2e103e2`), built RAM-only interactive Seed Wi-Fi TUI (`net-wifi.sh`) with `0600` concatenated-cpio RAM handoff across `kexec` (`init`), and added the live Debian 13 Phase Node Console TUI (`phase-console-tui.sh` + `phase-tui.service` on `tty1`, `[W]` local WASM receipt, `[C]` live LUCID gateway, `[N]` Wi-Fi, `[L]` logs, `[S]` shell; **22/22** `smoke-verify.sh`, `44.49 MiB` SquashFS, `129 MiB` GPT UEFI `.img`).

### `v0.3.8` Stable Release: Full MCP `2026-07-28` Client Parity, Unified Tool Trust & Hot-Import Context Fix (`d827df8` → `cdb35b9`, 2026-12-13)

- **Hot-Import & Starter GGUF Context-Length Fix (`5fd4c2a`):** `ContentPlane::local_context_length()` propagated into `handle_control_provide` and `starter_models.rs` so newly provided/downloaded models immediately advertise `--llama-ctx-size` to OpenCode & Open WebUI (**23/23** `content::tests`).
- **Signed Dual-Arch `v0.3.8` (`cdb35b9`):** `Release Bundles` (`49102417962`), `CI`, and `Website` green; 6/6 Apple notarizations + 4/4 `Notarized Developer ID` staples (`aarch64` + `x86_64`), 12/12 assets + unified `SHA256SUMS.txt` published live (`https://github.com/msitarzewski/phase/releases/tag/v0.3.8`).

- **Unified Local + Trusted Circle Tool Approval Trust (`d827df8`):** Unified `"local" | "trusted-circle" | "trusted-circle-sharded"` in `decide_tool_policy` (`tools_hub.rs`) and `ChatPanel.svelte`, keeping browser navigation/script tools session-only and Public Pool tool-free, plus direct `Always allow` toggles on DuckDuckGo Web Search & Web Fetch in `ToolsHubModal.svelte`.
- **Full MCP `2026-07-28` Client Parity (`4beda3f`, `1cdfc9d`, `be8146b`, `743e38a`, 0 new crates):** Built in 3 parallel Glass-tab lanes (`wave-mcp-2026-full-parity`) and hardened via dual cross-model Codex↔Claude adversarial audits (0 CRITICAL; all High/Medium/key Low remediated): Remote OAuth 2.1 (`mcp_oauth.rs`, PKCE `S256`, RFC 9728 PRM, CIMD `/oauth/lucid-client.json` + RFC 7591 DCR, RFC 8707 `resource`, RFC 9207 `iss`, native provider confirmation & issuer pinning, `0600` Rust-only token store), MCP Resources & Prompts (`mcp_extensions.rs`, `mcpContext.ts`, composer attachment chips & `/` prompt picker with sticky Public Pool & Tor isolation), and Interactive MRTR (`mcp_mrtr.rs`, `mcpElicitation.ts`, single-use login-bound `PendingMrtrStore`, `elicitation/create` form card, `roots/list` approved-folders-only, no 401 replay). Verified **206/206** Desktop Rust tests, **249/249** Desktop frontend tests, `clippy -D warnings`, `rustfmt`, `svelte-check` 0/0, `vite build`, and `scripts/build_site.py`.

### `v0.3.7` Activity Monitor Charting, Cross-Model Fact-Check Verification, Mobile Web Chat & Sharded Provenance (`d890fb8` → `b66155d`, 2026-12-12 → 2026-12-13)

- **Activity Monitor Round-Trip Time Chart & Ambient Serving Pill (`ollama/mod.rs`, `monitorChart.ts`, `MonitorWindow.svelte`, `App.svelte`):** Raised recent telemetry ring buffer to `512`; added interactive inline SVG time-series chart (`Live`/`15m`/`1h`/`24h`, `Activity`/`tok/s`/`TTFT`/`Total`), p50/p95 TTFT & avg tok/s strip, color-coded `Public Pool`/`Circle`/`Local`/`Warm` caller breakdown chips, `Public Pool Client` Topology label, and ambient Desktop footer Serving pill (`211/211` frontend tests, `svelte-check` 0/0, `vite build` clean).
- **Independent Cross-Model Fact-Check Verification & Grounding (`web_gateway.rs`, `web_gateway.html`, `web_gateway_enhanced.html`, `tests/web_gateway.rs`):** Two-query verification resolver, `EvidenceRelevance` gate (`matched`/`weak`/`off_topic`) with bounded off-topic retry, Brave `extra_snippets=true` + 900-char passages, typographic HTML entity decoding, server-controlled `verify_claims: true` + `exclude_model` fresh-context cross-model audit (`VERIFY_AUDIT_MAX_TOKENS = 1536`), separated provenance drawer + Markdown export metadata, and one-click **Verify** button (**18/18** unit + **41/41** integration `web_gateway` tests).
- **Mobile Web Chat Redesign, Settings Modal & On-Device Voice (`web_gateway.html`, `web_gateway_enhanced.html`):** 5-tab Settings modal, opt-in Gradium Phonon 31M on-device TTS inside CSP-isolated `/enhanced-copilot`, animated Enhanced button + copilot summary chip + close buttons, viewport-edge scrollbar, mobile hamburger header (`<= 859px`), and simplified two-row composer with `#composer-opts-pop` popover (CDP verified at `390×844` with zero overflow/overlap).
- **Desktop Sharded Local Verification & Tool Provenance (`public_guard.rs`, `ollama/mod.rs`, `chatClient.ts`, `ChatPanel.svelte`, `chat_store.rs`):** Locally coordinated `trusted-circle-sharded` runs emit `X-Lucid-Verification: local` (fail-closed on `Pending`/`Failed`) and Desktop Chat persists/renders `Tools: 0 called (N offered)` provenance summaries (**154/154** `src-tauri` tests, `clippy -D warnings` clean).
- **Signed Dual-Arch `v0.3.7` (`b66155d`) & Live US/EU Rollout:** `Release Bundles` (`49082547298`) and `Website` green; 6/6 Apple notarizations + 4/4 `Notarized Developer ID` staples across `aarch64` & `x86_64`, 12/12 assets + unified `SHA256SUMS.txt` published; rolled out SHA-256-verified `lucidd 0.3.7` (`f4173f57e0e4…`) to US East & EU Frankfurt (`identity.key` intact, strict CSP, live `verify_claims` smoke check `receipt_verified` + `matched`).

### `v0.3.6` Four-Lane Wave: Opt-in WebGPU Co-Pilot, APFS CoW Imports, Intel Mac Builds & Phase Boot Step 2 (`519852e` → `fd35745`, 2026-12-12)

- **Opt-in Enhanced Web Chat (Local WebGPU Co-Pilot) & iOS Keyboard Polish (`web_gateway.rs`, `web_gateway.html`, `web_gateway_enhanced.html`, `tests/web_gateway.rs`):** Zero CSP regression on standard `/` (`+frame-src 'self'`), CSP-isolated `/enhanced-copilot` iframe (Chrome Built-in AI → WebGPU `Qwen3 0.6B`/`Qwen2.5 0.5B`/`SmolLM2 360M` → rules fallback), pre-send PII/secret redaction, multi-turn search triage + bounded `search_query`, 100% local compaction, `Try $agent` suggestions, and `--vvh` `visualViewport` + single-row composer + compact `$agent` popover for iOS keyboards (**39/39** `web_gateway` integration + **13/13** unit tests).
- **APFS `clonefile` & Linux `--reflink=always` CoW Imports (`artifacts.rs`, `registry/mod.rs`):** Zero-copy local GGUF imports into `ArtifactStore` with `#![deny(unsafe_code)]`, 0 new crates, TOCTOU-safe SHA-256 verification on staged clones, and automatic streaming fallback for cross-volume / non-APFS / Finder-locked (`chflags uchg`) sources (**60/60** unit + 1 doctest).
- **Intel Mac (`x86_64-apple-darwin`) Consumer-First Build & Dual-Arch Notarization (`release.yml`, `sign-macos-release.sh`, `install-lucid.sh`, `lib.rs`, `OnboardingSheet.svelte`, `releases.html`):** Cross-compiled `x86_64` CLI + Desktop on `macos-latest`, dual-arch Apple notarization + stapling (6 notarizations, 4 staples), Rosetta-aware installer with staged arch/signature/smoke checks and backup/rollback swap, and full 32-byte Mach-O + bounded fat-slice validation in Desktop self-updater (**154/154** `src-tauri`, **204/204** Desktop frontend).
- **Phase Boot Step 2 Hardening & Verification (`boot/**`, `phase_verify.rs`, `phase_fetch.rs`, `step2-qualification.md`):** Strict `phase.nowrite=true`/`private` enforcement, removed `1.1.1.1` ping leaks, fail-closed signature + SHA-256 checks before `kexec`, `verify_strict` + `!is_weak` + `expires_at` + outer-vs-signed binding + `/etc/phase/not-before` replay floor, canonical `sha256:` + HTTPS-default fetch policy, Contract A preserved (**2/2**), **25/25** bin tests, **19/19** `smoke-verify.sh`, 6/6 Linux reproducible builds, and 4/4 real QEMU x86_64/arm64 boots with byte-identical writable disks.
- **Signed Dual-Arch `v0.3.6` (`fd35745`) & Live US/EU Rollout:** `Release Bundles` (`49013467186`), `CI` (`49013466347`), and `Website` (`49013466446`) green; 12/12 assets + unified `SHA256SUMS.txt` published; rolled out SHA-256-verified `lucidd 0.3.6` to US East (`0.3s` `receipt_verified`) and EU Frankfurt (`1.7s` `receipt_verified`) with both relays' `identity.key` unchanged.

### `v0.3.5` Smart Web Search Triage, Mobile `$agent` Polish & Desktop Storage Hygiene (`68b60a9` → `8785497`, 2026-12-12)

- **Smart Web Gateway Search Triage & Hybrid URL + Search (`web_gateway.rs`, `tests/web_gateway.rs`):** Skips redundant web searches on pure in-thread rewrite/transform follow-ups (preserving rate-limit tokens), carries forward the previous substantive user prompt on retry follow-ups, and runs hybrid web search alongside explicit URL fetch on multi-keyword research prompts (**35/35** `web_gateway` integration tests + `web_search_triage` unit test).
- **Mobile / Compact-Screen `$agent` Popover (`web_gateway.html`):** Added `visualViewport`-aware `fitAgentPopoverHeight()` + CSS `dvh` height clamping and `body.kbd-open` static footer hiding + safe-area insets for iOS Safari / fold front screens (`0 innerHTML`).
- **Desktop `Stop Providing` Fix & Safe Verified-Cache Cleanup (`artifacts.rs`, `ollama/mod.rs`, `lib.rs`, `api.ts`, `App.svelte`):** Fixed case-insensitive `handle_control_provide` removal for MixedCase LM Studio models, added symlink-safe `ArtifactStore::remove_blob` + `purge_cached_model_artifacts` + Desktop **Remove from Cache** button (never touches original LM Studio/Ollama files), and added 24h stale `control-*.token` pruning on Desktop launch (**150/150** `src-tauri`, **204/204** Desktop frontend, `svelte-check` 0/0, strict `clippy -D warnings` clean).
- **Signed & Apple-Notarized `v0.3.5` (`8785497`) & Live US/EU Rollout:** `Release Bundles` (`48990337594`), `CI`, and `Website` green; macOS notarized + stapled (`10/10` assets + unified `SHA256SUMS.txt`); rolled out SHA-256-verified `lucidd 0.3.5` to US East & EU Frankfurt (both relays' `identity.key` unchanged) and live-verified rewrite-search skip + mobile popover fix + `receipt_verified` across both regions.

### `v0.3.4` Agency Agents `$typeahead` (Desktop + Web Chat) & Web Chat Auto-Compaction (`66d9903` → `0bd8372`, 2026-12-12)

- **Pinned Agency Agents Catalog (`scripts/sync-agency-agents.py`):** Deterministic MIT snapshot of `msitarzewski/agency-agents@dca2ec4dfad6` (283 agents across 18 divisions, 10 featured picks, distilled to `429 KB` / avg `1,080` chars per prompt, safety-linted, zero emojis, offline `--check` verified) bundled cleanly into `lucidd` and `lucid-desktop` (**0 new crates**).
- **Web Gateway & Web Chat (`web_gateway.rs`, `web_gateway.html`):** Metadata-only `GET /api/gateway/agents`, fail-closed server-side `"agent": "<slug>"` persona injection, raised `36` messages / `32,768` chars window, server-controlled `"compact": true` turns (`768` token cap, strips client `system` roles), pure-DOM (`0 innerHTML`) `$` typeahead popover + persistent swappable specialist chip (IndexedDB persisted), and automatic ~80% browser compaction with collapsible divider and silent sliding-window fallback (**34/34** `web_gateway` integration tests).
- **LUCID Desktop (`agencyAgents.ts`, `ChatPanel.svelte`, `agencyAgents.test.ts`):** Matching `$` typeahead, persistent chip, `$` tray picker, and direct leading `$slug` send across Local, Trusted Circle, and Public Pool chats (**204/204** Desktop tests, `svelte-check` 0/0, `vite build` clean).
- **Signed & Apple-Notarized `v0.3.4` (`0bd8372`) & Live US/EU Rollout:** `Release Bundles` (`48942791862`), `CI`, and `Website` green; macOS artifacts notarized + stapled (`10/10` assets + unified `SHA256SUMS.txt`); rolled out SHA-256-verified `lucidd 0.3.4` to US East & EU Frankfurt (both relays' `identity.key` unchanged) and live-verified `GET /api/gateway/agents`, `$code-reviewer`, and `compact: true` (`receipt_verified`) across both regions.

### `v0.3.3` Stable Release, Phase 2 Brain-Dead Joining & Sharing, Dual-Model Trust Hardening & US/EU Gateway Rollout (`439b1ae` → `fbd64ce`, 2026-12-11 → 2026-12-12)

- **Brain-Dead Joining & Sharing Phase 2 (`439b1ae`):** Shipped Nearby on Wi-Fi (mDNS) 3-round commit-then-reveal 6-digit SAS pairing (strict `nearby_mdns_peers()` admission, opt-in 120s discoverability, cryptographic PeerId label, fail-closed in Tor/`outbound_only`) and Short Spoken Remote Pairing Codes (`742-coral-pine` CPace over Ristretto255 with constant-time MAC confirmation and atomic 3-attempt burn) over bounded `/phase/pair/1.0.0` Noise streams, plus Desktop Share/Join/SAS UI and live multi-daemon `scripts/lucid-eval.py` checks (**0 new crates in `Cargo.lock`**; QR code explicitly deferred until mobile exists).
- **Dual-Model Pre-`v0.3.3` Audit & Full Trust Hardening Wave (`2abe8a8`):** Audited by `GPT-6.3-Astra (High)` + `Claude Opus 5.5` (0 CRITICAL); fixed all Tier 1–3 findings across 25 files: `phase-net` cancellation-safe live-relay frame reads; pairing `attempt_gen` retry guard + commit-before-ACK resilience; queue deadline-first select; canary RAII `ProbeGuard`; loopback `/api/lucid/challenge` HMAC-SHA256 verification before Desktop sends bearer/prompts; `--mode consume-only` enforcement on `--web-gateway-listen`; Web Gateway multilingual UTF-8 slice & unary-minus fixes, `415`/`403` CSRF, `COOP`/`CORP`/`Permissions-Policy`, linear-time Markdown parsers + external hostname display; Desktop `ToolCallAuthority` single-use call binding, canonical JSON approval card with visible `\uXXXX` bidi escaping, `REDACTED_SECRET_SENTINEL`, dangerous loader env blocklist, HTTPS-only remote MCP + browser MCP public-URL guard, `O_NOFOLLOW` `read_local_file`, Rust-side attachment Public Pool refusal, optional Ed25519 `SHA256SUMS.txt.sig` verifier + strict downgrade guard, and pinned `chrome-devtools-mcp@1.16.0`.
- **Signed & Apple-Notarized `LUCID v0.3.3` (`fbd64ce`) & Live US/EU Gateway Rollout:** `Release Bundles` (`48928968786`), `CI`, and `Website` all green; macOS artifacts Developer ID signed, Apple-notarized, and stapled via `scripts/sign-macos-release.sh` (10/10 assets + unified `SHA256SUMS.txt`). Rolled out SHA-256-verified `lucidd 0.3.3` to US East (`chat.phasebased.net`) and EU Frankfurt (`eu.chat.phasebased.net`) with both cloud relays' `identity.key` preserved unchanged, and verified live `COOP`/`CORP`/`Permissions-Policy`, `415`/`403` CSRF, multilingual UTF-8 + `-5 + 3 = -2` helper, and `bench-gateway.py --model auto` `100%` `receipt_verified` across both regions.

### `v0.3.2` Stable Release, Phase 1 Brain-Dead Joining & Sharing, 4-Tier Real-Inference E2E Eval & Post-`v0.3.2` Polish (`299c2bd` → `69f2b6c`, 2026-12-11)

- **Brain-Dead Joining & Sharing Phase 1 (`299c2bd`):** Zero-knowledge `https://phasebased.net/join#<token>` universal handoff (`site/pages/join.html`), signed backward-compatible `mutual: bool` 1-step Circle pairing with explicit joiner consent (`POST /api/lucid/invite/inspect`, `accept_mutual`), live inviter join confirmation (`recent_joins` + strict `invitation_id` matching in `a850637`), live 3-step joiner stepper, and unified 1-switch Sharing card (default-OFF Public Pool preserved).
- **Repeatable 4-Tier Real-Inference E2E Eval Suite & Desktop Fixes (`41eba1f`):** Added executable `scripts/lucid-eval.py` (`local` + real 7.0 GB Gemma 4 30/70 Noise-RPC `cluster` + Parallels `Windows 11` cross-OS invite + live US/EU `web` gateways — **20/20 PASS**), persisted `chat_image_tool_enabled` (default `true`), fixed `Trusted Circle · Sharded · Local` provenance label, forwarded Gemma 4 `role: "tool"` `name`, and handled allowlisted ReAct tool slips.
- **Signed & Apple-Notarized `LUCID v0.3.2` (`5709ffe`):** Release Bundles CI green across Linux x86_64/ARM64, Apple Silicon macOS (signed, notarized, stapled), and Microsoft Azure Artifact Signed Windows x86_64 CLI + Desktop (10/10 assets + unified `SHA256SUMS.txt`), live on GitHub Releases and `phasebased.net/releases.html`.
- **Post-`v0.3.2` Polish (`a850637` → `69f2b6c`):** Strict `invitation_id` join matching (`inviteFlow.test.ts` 153/153 frontend tests), persisted Desktop sidebar/window/Activity Monitor visibility & multi-monitor-safe geometry across `Cmd+Q` (`src-tauri` 120/120), Activity Monitor single-line header & local GPU slice SVG polish, and warm-only pooled cluster sharing documentation (`is_warm_cluster_instance`) across Desktop + `site/help/` (`svelte-check` 0 errors / 0 warnings).

### `v0.3.1` Day-0 Onboarding Release, Web Gateway Hardening & Server-Side `Auto` Load Balancing (`417a171` → `c7e70e8`, 2026-12-10)

- **`LUCID v0.3.1` Signed, Apple-Notarized & Published (`417a171`):** Fixed clean-room stranger Public Pool catalog shadowing/DHT leaks (`handle_lucid_models`, `handle_tags`), redesigned Day-0 onboarding (`OnboardingSheet.svelte`, `App.svelte`), fixed all 10 adversarial review findings, passed clean-room stranger E2E gate (`receipt-verified`), and published `v0.3.1` (`10/10` CI, signed & stapled macOS, Azure-signed Windows, unified `SHA256SUMS.txt`).
- **12-Locale Web Gateways, Deterministic Helpers, Grounding & Firm-Ack BYOK (`5bf1c4d` → `331f382`):** Added Hindi & Marathi (12 locales), Lab-grouped model menu, live queue/prep status, `.md` export, `2048`-token reply limit, always-on UTC clock + verified math/unit/calendar SSE chips + zero-leak browser `Local clock`, post-cutoff `<live_web_results>` grounding fix, and opt-in `localStorage` BYOK key persistence (unchecked by default) with personal-device warning and required firm acknowledgment.
- **Wave `public-pool-hardening-v0.3.2` (`c7e70e8`, Agent Room + 4 Glass Tabs):** Shipped `docs/RECEIPT-SPEC.md` (with Rust+Python verified signed test vector), clickable 12-locale Receipt Provenance drawer (`web_gateway.html`, `0 innerHTML`) & Desktop `ChatPanel.svelte` honest scope + sanitized Copy provenance JSON, server-side `"model": "auto"` `AutoBalancer` (RAII `ModelLease`, decaying passive backpressure, idle `preferred_model` stickiness, zero-spray invariant, enriched stage timings), 30-client churn stress test (`12/12` unit + `30/30` integration + `129/129` Desktop frontend), `scripts/bench-gateway.py` (`635` dry-run checks), `docs/community-infrastructure.md`, and symlink-safe opt-in `--enable-web-gateway` in `scripts/setup-cloud-relay.sh`. Verified live on US East & EU Frankfurt (`4/4` `receipt_verified`, real cross-model fan-out, `p50 queue_wait_ms = 0`, both relay `identity.key`s preserved). See [261210 task record](tasks/2026-12/261210_v031-onboarding-web-hardening-and-auto-lb.md).

### `v0.3.0` Capability Mesh, Virtual Cluster Public Provider, Racksworth Bridge & Live `chat.phasebased.net` Web Gateway (`e0f3398` → `c346672`, 2026-12-09)

- **Capability Mesh & Racksworth `"Share with LUCID"` Bridge (`80acc7f`):** Generalized multi-modal capability catalog (`phase-protocol::capability`, `lucidd::router::capabilities`, Desktop unified capability picker/composer/renderers, and additive Racksworth bridge `engine/lucid_bridge.py` + `macos/LucidBridge.swift`), built in 3 parallel frontier tracks and cross-model adversarially audited (**1,066 automated tests passing, 0 failures**). Verified live cross-Mac P2P: 7 Racksworth capabilities discovered automatically over Noise P2P and `audio.speak` executed cross-Mac (**221,228 bytes valid RIFF WAV**, exact SHA-256 match, `receipt-verified`, **2,824 ms**).
- **Virtual Cluster Public Provider (`public_donate_cluster_models`, `80acc7f`):** Signed helper `public_cluster_work` consent bit on `CapacityOffer` + warm-instance admission (`is_warm_cluster_instance`); verified live across 3-GPU Trusted Circle (`M5 Max` Metal + `M1 Max` Metal + `Ubuntu RTX 5060 Ti` CUDA) serving `qwen3.6-35b-a3b-q4_k_m` over public HTTPS on `https://chat.phasebased.net/` in **365 ms** (`receipt_verified`).
- **Live Hosted Stateless Web Chat Gateway (`https://chat.phasebased.net/`, `5feff9a` → `c346672`):**
  - Hardened systemd deployment on Relay A (`User=lucid`, `ProtectSystem=strict`, `ProtectHome=read-only`, `PrivateTmp=yes`, Caddy HTTPS `flush_interval -1`, Relay A `identity.key` preserved).
  - Live SSE catalog pub-sub (`/api/gateway/events`), official Phase/LUCID Sparkle Crimson + Graphite UX with retina PNG icons (`/assets/icon-dark.png`, `/assets/icon-light.png`, `/favicon.png`), red `Get LUCID` CTA, `Cluster Verified` & `Ed25519 Receipt Verified` shield emblems, composer-integrated model menu, icon-only square-pen New Chat, bottom-pinned `100dvh` layout, opt-in browser **IndexedDB** local chat history (default OFF), and zero-`innerHTML` pure-DOM Markdown + collapsible `<think>` renderer (strict SHA-256 CSP).
  - SSRF-hardened opt-in `web_search` + `web_fetch` grounding (HTTPS port 443 only, DNS-pinned `resolve_to_addrs`, manual hop-by-hop redirect re-validation, full private/metadata/IPv6 blocklist, `<untrusted_web_context>` prompt-injection fence anchored to the latest user turn + UTC date, independent per-IP web rate limits & concurrency cap, live TechCrunch/BBC/HN news routing, explicit URL fetch-only priority), ephemeral tab-only BYOK **Brave Search** & **Tavily** keys (`sessionStorage`, hop-0 hardcoded API hosts, zero server storage/logging/peer exposure), and safe specific error diagnostics + one-click `Retry` card.
  - **Live Bug Fixes Verified:** Fixed mid-stream `### ` Markdown heading infinite loop (`7d73705`) and 1-bit `CanaryProbe::seed` overflow against `worker_llama::MAX_SEED = i32::MAX` (`c346672`, verified 100% attempt-#1 cold-start canary pass on all live models; 23/23 `web_gateway` integration tests + 11/11 `public_guard` unit tests + clippy `-D warnings` green).
- **Phase B4 Ephemeral Desktop Transport (`b0f1d0c`), Multimodal WAV/PDF Chat & Mesh Pill (`48c20f3`), & EU Web Gateway Mirror (`eu.chat.phasebased.net`):** 3-model cross-audited (Codex ↔ Claude Opus 5.5 + Gemini 4 Neon) with red-to-green regression tests for every confirmed finding (**916 `phase-net`/`lucidd` + 129 Desktop frontend + 116 Desktop Rust = 1,161 tests passing, 0 failures**), deployed EU Frankfurt HTTPS/HTTP3 gateway mirror on Relay B (preserving `identity.key`), updated `SECURITY.md` + `phasebased.net` for `v0.3.0`, and cut signed/Apple-notarized `v0.3.0` release.

### 3-Wave Public Access, Open Compute Network (B1–B3), Web Gateway, Speed Elevation & Pooled GPU Pulse (`f5dff61` → `fd34cd1`, 2026-12-08)

- **Wave 1 — Day-0 Local Starter Text & Vision Models (`8c31a44`, hardened in `ae74fd1`/`fd34cd1`):** Pinned ungated HuggingFace GGUF starter pack catalog (`crates/lucidd/src/starter_models.rs`) with SHA-256 + GGUF header checks, companion `mmproj` downloads, live progress/cancel, held advisory `.tmp` locks through rename, serialized startup hydration + post-import CID verification, `verify_only` setup flow, empty-welcome `"Recommended for this device"` card, `Models → Text` integration, and fixed `OnboardingSheet.svelte:282` copy.
- **Wave 2 — Open Public Compute Network B1–B3 (`0e395b7`, `b9e1651`, `7d2ce8d`, hardened in `ae74fd1`/`fd34cd1`):**
  - Independent, **default-OFF** `public_consume_enabled` & `public_donate_enabled` flags in `node_config.rs`, strict `Local > TrustedCircle > PublicPool` slot preemption (`SlotQueue::acquire_preempting_public`), whole-model text-only public isolation, separate `public_replay_cache`, per-event pause/donation stop checks on live & batch public drains, and namespace-isolated rendezvous quotas (`phase-lucid-public-v1`) in `phase-net/src/discovery/mod.rs`.
  - Persisted `Quarantined` reputation + probation/backoff (`reputation.rs`), immutable `RouteVia::PublicPool` binding, CID-keyed `CanaryQualifier` (`public_guard.rs`) with isolated probe evidence and immediate revocation on live-stream integrity strikes, fail-closed Desktop `X-Lucid-No-Public-Fallback` private-chat guard, stripped public-safe system prompts, tool lockdown, and honest Route/Verification badges (`chat.rs`, `chatClient.ts`, `ChatPanel.svelte`).
- **Wave 3 — Stateless Public Web Chat Gateway (`b0563b0`, `7d2ce8d`, hardened in `ae74fd1`/`fd34cd1`):** Zero-login, zero-prompt-logging browser chat gateway (`--web-gateway-listen` requiring `--mode consume-only --ephemeral-identity` with private `0700` temp sidecars), strict SHA-256 hash-locked CSP, global (256) & per-IP (8) connection caps, 10s header/body read timeouts, accept-error backoff, IPv6 `/64` rate-limit bucketing with idle LRU eviction, 5s `/health` & `/models` cache, and sanitized upstream errors (`web_gateway.rs`, `web_gateway.html`).
- **Speed/Ping Elevation & Pooled GPU Telemetry (`d666cfa`, `fd34cd1`):** Passive `libp2p::ping` RTT + path (`Direct > DCUtR > Relayed`) and client-observed `token_chunks` throughput EWMA integrated into pure total-order `CandidateRankKey` (reputation score band strictly outranks load/speed), plus PII-free `public_pool_network_stats` deriving conservative Sybil-capped pooled GPU capacity from verified starter CIDs / parameter scale (max 128 GiB/peer, 3-provider privacy floor for aggregate RTT/tok/s), rendered in `#pool-pulse` on the web gateway and Desktop Settings → General.
- **`v0.2.0` Stable Cut, 7-Host Rollout, Security Policy & Site Flip (2026-12-09):** Published signed/notarized `v0.2.0` (`6fc0ffd`, Release Bundles 10/10 green, macOS stapled via `lucid-notary` Keychain profile, Azure-signed Windows, unified `SHA256SUMS.txt`), upgraded and SHA-256-verified all 7 online fleet hosts (3 Apple Silicon Macs, Ubuntu Desktop RTX 5060 Ti, Ubuntu MacBook Pro, Relay A `nyc3`, Relay B `fra1` with preserved `identity.key`s), enabled GitHub Private Vulnerability Reporting, authored `SECURITY.md` + `.github/ISSUE_TEMPLATE/`, and flipped `phasebased.net` + `README.md` to `v0.2.0` stable with Public Pool & Web Gateway operator guides. Process rule added to [projectRules.md](projectRules.md#cross-model-audit--hardening-protocol). See [261208_public-access-3waves.md](tasks/2026-12/261208_public-access-3waves.md).

### `v0.2.0` Phase A Hardening, 3-Machine Verification, Curated LUMEN Downloads & 9-Job E2E (`c998833` → `8748f16`, 2026-12-07 → 2026-12-08)

- **Dual-Validated Phase A Security & Release Hardening (`c998833`, `8757081`):** Independent audits by Codex GPT-6.2-Astra and Claude Opus 5.5 converged to unanimous `PASS` across all 11 release blockers and follow-up regressions — macOS `codesign -R` leading `=` + Team ID `7JQGQ7CRH8` pinning + Mach-O host check + pre-canonicalize symlink rejection; `/releases/latest` stable channel lookup + prerelease rejection; live `auto_providing_config` fail-closed inbound relay gate; persisted `dht_allowed_models` + permanent `lock_dht_publish_disabled()` in `ConsumeOnly`/Tor; Trusted-Circle-anchored `/api/lucid/pull`; fail-closed HTTP 500 peer revocation; `NodeConfigStore::lock_mutations()` serialized config/policy mutations with symmetric rollback; `ggml-rpc-server -c` & FNV hardlink removal + isolated `slice-cache-v2` with RAII temp cleanup + startup sweep; `RLIMIT_CORE = 0`; scoped LUMEN scratch directories; bundled `LICENSE-AGPL-3.0` + `LICENSE-APACHE-2.0`; and draft-until-signed release & security CI workflows.
- **Desktop Apple HIG Settings, Popover & Unified `Models` Modal (`cb068ac`, `1c817ca`, `8748f16`):** Apple HIG Settings sidebar with scroll-to-top + auto-saving Memory & Disk sliders, full-range disk picker, engine conflict recovery, nowrap Software Updates actions, working menubar popover `Settings…`, green `Verified` LUMEN runtime badge, unlocked `Allow Chat to Generate Images` switch, and unified `Models` modal (`Text | Images`).
- **Curated One-Click Verified LUMEN Image Downloads (`8748f16`):** Compile-time SHA-256-pinned ungated HuggingFace catalog (`FLUX.3 Klein` 6.35 GiB, `Qwen Image 2.1 Turbo` 9.34 GiB, `Stable Diffusion 1.5` 3.97 GiB) in `crates/lucidd/src/image_engine.rs` with HTTPS origin/redirect allowlist (`huggingface.co`, `*.huggingface.co`, `*.hf.co`), Tor fail-closed, live progress & cancel, GGUF v2/v3 + SafeTensors header validation, and automatic managed disk cleanup on remove.
- **QA & Physical Verification:**
  - Automated QA: `phase-net` 68/68, `lucidd` 696/696 (plus 3 new `image_engine` catalog/GGUF/permission tests → 16/16 `image_engine`), `lucid-desktop` Rust 88/88, `svelte-check` 0/0, Desktop `npm test` 38/38, `vite build`, `rustfmt` clean; Developer ID signed (`7JQGQ7CRH8`) and verified via `codesign --verify --deep --strict -R`.
  - Live 3-machine physical verification (`8757081` across Mac M5 Max, Mac M1 Max, Ubuntu Desktop RTX 5060 Ti CUDA): cross-OS 3-machine chain verified (`qwen3.8-iq3xxs:latest` `18.4 tok/s`, `X-Lucid-Receipt-Verified: true`; `gemma-4-12b` warm `0.29s` / `23.9 tok/s`; `433` `slice-cache-v2` dedup hits saving `16.0 GiB`).
  - Live 9-job all-workload E2E (`8748f16`): peer-relayed text, 12B & 35B MoE sharded text, local-only fail-closed guard (`HTTP 503`), verified HF downloads + generations for `sd15` (512×512), `flux3-klein` (1024×1024), `flux3-klein` reference edit (`img2img`), `qwen-image-2.1-turbo` (1024×1024), and multimodal Vision (`gemma-4-12b-it-qat-q4_0` inspecting the generated prism PNG) all passed.
- **3-Wave Public Access Plan Recorded:** [public-access-and-open-network-plan.md](plans/public-access-and-open-network-plan.md) & [261208 task record](tasks/2026-12/261208_v020-hardening-lumen-curated-downloads-and-e2e.md).

### Four-lane delivery: Chat Context Management, LUMEN Managed `sd-cli`, PLASM Trusted Circle & Phase Boot Step 1 (`79af763`, 2026-12-06)

- Merged all four independently audited tracks (**4/4 `PASS — MERGE`**, zero conflicts) into `main` at `79af763`: Desktop Chat context management + configurable local reply length (`1K–16K` local / `8192` strict remote peer cap), LUMEN compile-time SHA-256-pinned managed `sd-cli` runtime distribution & lifecycle hardening (Windows & Tor fail-closed), PLASM default-deny Trusted Circle WASM sharing (**7/7 live two-Mac physical verification PASS** via `scripts/plasm-circle-two-host.sh`), and Phase Boot Step 1 renewal + daemon consolidation inventories.
- Combined QA: **1,137 Rust tests passed, 0 failed, 9 pre-existing ignored**; **38/38** frontend tests; `svelte-check` 0/0; `check-managed-runtimes.py --verify-local` PASS. Website live on `https://phasebased.net/`. See [261206 task record](tasks/2026-12/261206_four-lane-context-lumen-plasm-boot.md).

### Phase Boot renewal and compute consolidation (2026-12-06)

**Safe. Open. Global compute.** Preserve Phase Boot as a dedicated portable privacy-focused product in the monorepo, with its own roadmap and release/hardware/security qualification. Its original November 2025 boot/provider functionality and PHP/boot compatibility remain protected. The existing managed `lucidd` engine is the primary operational path; preserve workload libraries and migrate redundant standalone compute-serving entry points only after parity. Keep the LUCID public distribution track moving independently. See [accepted decision](decisions.md#2026-12-06-safe-open-global-compute-and-phase-boot-renewal) and [Boot roadmap](releases/boot/README.md#december-2026-renewal-roadmap). No Boot renewal implementation or release is claimed yet.


### LUMEN + PLASM development integration (2026-12-06)

`main` at `7e3547a` now includes first-party LUMEN image generation and separate local-only PLASM numerical compute. Physical two-Mac LUMEN generation (1024×1024, 31+1 blocks, 255.445 s), opt-in/refusal/revocation/re-enable recovery, and local WASM receipt parity passed. Integration QA passed 1,064 Rust tests (eight pre-existing ignored), with clean formatting, Clippy, Svelte checks and build. Development integration is approved; public release, signed runtime distribution, cross-platform and privacy-mode qualification, and Trusted Circle PLASM participation remain open. Providing capacity is always opt-in; consuming capacity does not imply volunteering the device. See [decision](decisions.md#2026-12-06-multi-workload-engine-integration-opt-in-provision-and-staged-public-distribution) and [task evidence](tasks/2026-12/README.md#2026-12-06-lumen-and-plasm-development-integration-and-physical-qualification).


### First Live 81 GB 3-GPU Cross-OS/Cross-Vendor `deepseek-v4-flash` Sharding, Pool-Aware Desktop UI, Idle Unload, & Transport Tuning (`8427628` → `7b0f59a`, 2026-12-01)

- **Flagship 3-GPU Heterogeneous Milestone (`Run #16`, `7b0f59a`, [task record](tasks/2026-12/261201_three-gpu-deepseek-pool-sharding-and-hig.md))**:
  - Sharded **`deepseek-v4-flash:0731` (`80.76 GiB` / `86.7 GB`, 43 layers)** automatically via Discrete Slice Quorum (`27/27` slices, `121.5 GiB` pool) across **Mac M5 Max Metal (`34/43L`, 90 GiB budget)** + **Ubuntu Desktop NVIDIA RTX 5060 Ti CUDA 12.8 (`3/43L`, 11.7 GiB)** + **Mac M1 Max Metal (`6/43L`, 19.8 GiB)** with zero SSH tunnels and zero manual split flags.
  - Measured **`94.5 MiB/s` (~755 Mbps)** wired CUDA weight streaming over Noise-encrypted `/phase/shard-rpc/1.0.0`, **`2.33 s` warm TTFT / `8.2 tok/s`** decode (`67 tokens` in `10.55 s`), and **two live-verified `600s` automatic idle unloads** freeing local + helper GPU memory.
- **Pool-Aware Backend, Explicit Budget Ceiling, Idle Unload, & Perf Fixes (`7b0f59a`, `26fd926`)**:
  - Added `ClusterSpreadMode` (`LocalFirst` | `Spread`), `cluster_pause_on_relayed` cellular roaming guard, live `PoolSummary` on `GET /api/lucid/models`, single-source-of-truth quorum fit across Models/Cluster/Chat, two-tier `effective_helper_budget_with_ceiling()` (conservative `Auto`, explicit slider up to 75% Metal / 90% CUDA), `LlamaCppWorker::watch_idle_models()` (10m default), `256 KiB` `BufReader` GGUF header parser fix (eliminated 1,600% CPU `/api/lucid/models` timeout), `TCP_NODELAY` + `256 KiB` shard-RPC splice buffers, `900s` sharded load timeout (`20m` Chat timeout), specific helper/local GPU OOM + load-timeout Chat errors, full `/v1/models` metadata + multi-model `lucidd opencode`/`pi` launchers, and `qwen3vl` GGUF incompatibility guard.
- **Desktop Apple HIG & Visual Polish (`8427628`, `5c6d6ed`, `9122f74`, `7b0f59a`)**:
  - Light/Dark/System theming, 100% emoji purge (replaced with outline SVGs across Desktop, daemon, and `site/`), rounded transparent menubar popover, native `TitleBarStyle::Transparent` Activity Monitor with centered `Flow | Metrics`, sticky modal headers (`X`) / footers / `Esc`, inline Join errors, and flush edge-to-edge Chat modal sheet.
- **Verification**: `clippy --all-targets -- -D warnings` clean across `phase-net`, `lucidd`, and `lucid-desktop`; 140/140 targeted `lucidd` tests + 34/34 `lucid-desktop` tests + `svelte-check` 0/0 green.

### Multi-Agent Wave 1 (`v0.2.0-rc9`, Live Fleet-Wide) & Wave 2 (`v0.2.0-rc10`, 2026-11-27)

- **Wave 1 Security & Lifecycle Hardening (`v0.2.0-rc9`, `b298a20`, CI + Release Bundles green in `19m 45s`, deployed SHA-256-verified to all 5 physical fleet nodes)**:
  - **Subprocess & Network Hardening (`2a63689`)**: per-spawn random 256-bit `LLAMA_API_KEY` env auth + `--cors-origins localhost --no-cors-credentials --no-webui --no-slots`, hung `llama-server` kill + RAII port release + deferred LRU eviction, `--llama-tensor-split` fail-fast + live `cluster_enabled` RPC gating + `RouteVia::TrustedCircleSharded` (`X-Lucid-Local-Only` refusal), dropped global `phase-net` outbound stream `Mutex`, removed hardcoded backend strings from `phase-net`, MLX inode-based restart fast path.
  - **HTTP & Consumer Authz Hardening (`ec70424`)**: strict single-header loopback `Host` `403` guard against DNS rebinding, consumer default-deny remote routing (enrolled issuers + `--pin-peer` only; opt-in `--allow-open-peers`), `:latest` local-first routing before DHT lookup, inbound live-relay `Accepted` + `Progress("model_load")` keepalives past 30s, honest `bench.rs` separating `local_commitments` from `receipt_verified_count` and tagging `self-reported tok/s`, disjoint port allocator in `http_api.rs` (15/15 consecutive passes).
- **Wave 2 Integration (`v0.2.0-rc10`, zero merge conflicts across 4 agents, 569 workspace tests + 6 Tauri tests green)**:
  - **Native `/phase/shard-rpc/1.0.0` Noise-Encrypted libp2p Tunnel (`90e9789`)**: workload-neutral opaque tunnel in `phase-net` + `--shard-rpc-bridge-port` provider gate (`cluster_enabled` + explicit enrollment, `PolicyEngine::is_explicitly_enrolled_submitter`) + `--llama-rpc-peers` ephemeral loopback proxy with `ggml-rpc HELLO` pre-gating; verified live on pinned `b12651` transferring `70.6 MB` weights (`cosine 1.000000`).
  - **Bounded Independent Correctness Evidence (`2d070ee`, `5eba8ce`)**: `X-Lucid-Trust-Label` (`local`, `remote-pending`, `remote-receipt-verified`, `remote-spot-checked`, `trusted-circle-sharded`) across `/api/chat`, `/api/generate`, and `/api/lucid/cluster/execute`; symmetric consistency penalty on verified two-peer disagreement; v1 backward-compatible evidence store.
  - **Desktop Cluster UX, Authorized Peer Visibility, Built-in Chat & Tor Relay (`c91748f`, `2e4e3c8`, `135d4f0`, `59e8da0`)**: removed fabricated desktop preview data, exposed `authorized: bool` on `/api/lucid/peers` and `/api/lucid/cluster`, added memory-only `<ChatPanel />` modal (`src-tauri/src/chat.rs`), opt-in `setup-cloud-relay.sh --port 443` (`User=lucid` + `CAP_NET_BIND_SERVICE`), and honest [docs/tails-and-tor-guide.md](../docs/tails-and-tor-guide.md).
  - **Co-Tenant `llama-server` KV-Cache Side-Channel Fix + 4-Agent Privacy RFC Review**: closed the live ~15 ms vs ~800 ms prompt-confirmation side channel measured on `b12651` by enforcing `--no-cache-prompt --cache-ram 0 --cache-reuse 0` + `cache_prompt: false` and redacting raw backend error bodies from signed receipts — **empirically re-verified on `v0.2.0-rc10` + `b12651` (`gemma-4-12B`)**: Prompt A cold `3,415.8 ms` vs repeat `3,131.2 ms` (`0.92×`) vs after-B `3,187.6 ms` (`0.93×`), Prompt B cold `3,079.2 ms` vs repeat `3,042.3 ms` (`0.99×`), `prompt_eval` recomputed in full every request (`9,447` / `8,347`); captured multi-agent privacy synthesis in [antigravity-synthesis.md](releases/lucid-v0.2/reviews/privacy-inference-rfc/antigravity-synthesis.md).

### Physical Fleet Qualification, WAN MLX, & Real Sliced 2-Mac Inference (`v0.2.0-rc4` → `v0.2.0-rc8+`, 2026-11-26 → 2026-11-27)

- **Live 5-Node Physical Fleet & Public DNS**: Provisioned hardened Cloud Relay (`User=lucid`, TCP `4001`, `16.0 MiB` RSS, Caddy untouched) and updated `bootstrap.phasebased.net` TXT via Porkbun v3 API; deployed `v0.2.0-rc8` (`3eec1de`, CI + Release Bundles green in `25m56s`) across all 5 physical nodes.
- **Benchmark Progression (`lucidd bench`, `122/122` remote peer-verified Ed25519 receipts across Runs #1–#5B, #7A–#8, #10A–#12D + `6/6` local commitments in Run #6 + `2/2` chained stage receipts in Run #9 stub)**: Progressed from `3.7 ch/s` (Run #1 CPU) → `24.7 tok/s` (Run #5B Metal) → `66.7 tok/s` (Run #6 local MLX) → `67.1 tok/s` (`85 ms` TTFT, Run #7B WAN MLX) → **`71.3 tok/s` (`124 ms` TTFT, Run #10A Cellular+ProtonVPN M5 Max MLX → Ubuntu Desktop)** → **`98.0 tok/s` combined simultaneous 2-Mac burst** (`69.2` Cellular MLX + `28.8` Home M1 Max Metal @ `606 ms` TTFT, Run #10C).
- **First Real Sliced 2-Mac LLM Inference (`Runs #11–#12D`)**: Wired strict loopback-only `--llama-rpc-servers` + `--llama-tensor-split` (`b97f93e`) and sliced ONE `6.98 GB` `gemma-4-12B-it-QAT-Q4_0` across **`135.6 GiB` pooled Metal 4** (`90%` M5 Max `MTL0` + `10%` M1 Max `RPC0` via `ggml-rpc-server -c`) streaming real tokens to Ubuntu Desktop via Cloud Relay across a 3-point RTT scaling curve: **`5.7 tok/s`** Cellular+VPN (`2,447 ms` TTFT, `42.1s` cold load) → **`16.4 tok/s`** 10G+ProtonVPN/Tailscale (`619 ms` TTFT, `7.4s` warm load) → **`21.3 tok/s` (`25.0 tok/s` decode, `431 ms` TTFT, `5.4s` warm load)** on Direct LAN.
- **Physical 10.18 GB P2P Pull + Security & WAN Reliability Fixes**: Verified `10.18 GB` pull + `172 MiB` interrupt & exact-offset resume, uninvited DCUtR peer default-deny, baseline `x86-64` Ivy Bridge fix (`0 SIGILL`), `2,194×` startup catalog restore speedup (`20.19s → 9.2 ms`), `ring::digest::SHA256` (`7.8×` faster), `mlx-lm 0.32.x` `delta.reasoning`, `SIGTERM`/`SIGINT` child reaping, `model_peers_cache` (`123×` WAN TTFT speedup), WAN DHT enrollment `QUERY_DEADLINE` (`5s → 15s`), WAN catalog expiration resilience + concurrent `buffered(8)` discovery (`a1849f0`), and `POST /api/lucid/cluster/execute` (`Run #9`, `51.5 ms`).
- **Next Parallel Handoff**: See [multi-agent-sprint-plan.md](releases/lucid-v0.2/multi-agent-sprint-plan.md) (Tracks A, B, and C) and [261126 task record](tasks/2026-11/261126_physical-fleet-qualification-and-real-sliced-inference.md).

### Self-configuring `lucidd`, Tauri v2 desktop app, `lucidd bench`, & Tier-1 `ShardWorker` foundation (2026-11-23 → 2026-11-25)

- **Security dependency refresh (`v0.2.0-rc2`, `742b208`/`8521226`)**: Upgraded `libp2p 0.56 -> 0.57.1` & `libp2p-stream 0.4 -> 0.5.0-alpha` (eliminating `hickory-proto 0.25.2`), `wasmtime 36.0.20 -> 36.0.23`, `hickory-* -> 0.26.3`, `url -> 2.5.9`, and `rustix -> 1.1.6`. Cleared 17 newly published RustSec advisories; 0 vulnerabilities across root and Tauri `Cargo.lock`.
- **Self-configuring `lucidd` + cross-platform Tauri v2 desktop app (`v0.2.0-rc3`, `640aa73`; [task record](tasks/2026-11/261123_apple-simple-lucid-desktop.md))**:
  - Read-only machine capability probe (`node_config.rs`), SHA-256-pinned `ggml-org/llama.cpp b12651` runtime manager (`runtime_manager.rs`), permission-first `/api/lucid/*` control API (`confirm_permission: true`, loopback-only, bearer-token auth), zero-flag safe `NodeMode::Auto`, and CLI subcommands (`probe`, `models`, `peers`, `invite`, `join`).
  - Sandboxed cross-platform **Tauri v2 + Svelte 5** desktop app (`apps/lucid-desktop/`, `#![deny(unsafe_code)]`, bearer token isolated from WebView, strict CSP, `lucid://` deep links, tray) shipping macOS `.dmg` (14.1 MiB) + Ubuntu x86_64/ARM64 `.deb` (15.0 / 14.5 MiB) on GitHub Releases.
- **Cloud Relay bootstrap (`5950ced`/`ff20af3`)**: Added `scripts/setup-cloud-relay.sh` supporting invocation as `root` on fresh droplets by creating a locked-down unprivileged `lucid` user + hardened systemd unit (`User=lucid`), opening only `4001/tcp` in `ufw` without touching Caddy (`80/443`) or Tailscale.
- **Ollama/multi-folder serving, P2P pull UI, HTTP boundary tests, `lucidd bench`, & `ShardWorker` foundation (`b5bcee9`; [task record](tasks/2026-11/261125_shardworker-foundation-and-bench.md))**:
  - Added safe GGUF hot-import (`import_verified_gguf_file`) supporting Ollama blobs (`~/.ollama/models/blobs/sha256-*`), LM Studio nested directories, and custom approved folders (rejects symlinks, validates `GGUF` magic), plus 1-click `POST /api/lucid/pull` in `apps/lucid-desktop`.
  - Added real-process `/api/lucid/*` sandbox/auth/consent tests (`crates/lucidd/tests/http_api.rs`) and resolved the intermittent `fake_llama_server` `AddrInUse` port-teardown flake (5/5 consecutive `llama_worker` repeats pass).
  - Added `lucidd bench` (`crates/lucidd/src/bench.rs`) for the whole-model independent-job baseline and Tier-1 Trusted-Circle `ShardWorker` planner + coordinator-signed `ShardPartitionPlan` + chained `ShardStageReceipt` verifier (`crates/lucidd/src/shard_plan.rs`, `UntrustedSpotChecked` fail-closed) + full 7-question ADR draft ([shardworker-adr.md](releases/lucid-v0.2/shardworker-adr.md)).
  - Verified 6/6 GitHub Actions CI green (`run 45735251912`), local `cargo test --workspace` green, and local `~/.local/bin/lucidd` + `~/Applications/LUCID.app` rebuilt and verified.

### Workspace/runtime efficiency & physical qualification plan (2026-11-22)

- Completed the workspace, build/CI, runtime hot-path, and structural efficiency pass on `feat/lucid-consumer-experience`: reclaimed ~140 GB net of stale build/cross-target/boot/validation blob bloat, removed committed v0.1.0 binaries under `dist/`, unified `[workspace.dependencies]` (eliminating `tower 0.4`, `tower-http 0.5`, and `native-tls` from `Cargo.lock` and dropping unused `phase-net`/`phase-manifest` deps from `phase-artifact-server`), batched `scripts/phase-validate.sh` fingerprinting and removed duplicate `qualification` test re-runs, and split `rustfmt` into a fast CI job.
- Fixed concrete hot paths: lock-free `DashMap` fast path in `LlamaCppWorker::ensure_loaded`, shared `wasmtime::Engine`/`Linker` + 64-module SHA-256 cache + `StoreLimits` in `plasm`, zero-clone `CompiledPolicy` + reusable `sysinfo::Components` in `PolicyEngine`, shared zero-extra-allocation `crates/lucidd/src/backend_io.rs` for `worker_llama` and `worker_mlx`, `O(n)` `sanitize_for_log` + async `tokio::fs::metadata` in `ollama`, `hex::encode` in `ModelCid::to_hex`, zero-clone `canonical.rs` sorting, concurrent `async let` + event-driven shutdown + background polling backoff in `apps/lucid-macos`, and split 7 oversized Rust modules into `<mod>/mod.rs` + `<mod>/tests.rs`.
- Added installable release automation (`.github/workflows/release.yml`, `scripts/install-lucid.sh`, `scripts/fleet-install.sh`, `.phase-fleet.env.example` + gitignored `.phase-fleet.local.env`) and scrubbed private hostnames, SSH aliases, usernames, and real IPs from repository documentation.
- Verification on Mac M5 Max (128GB RAM, macOS 27.3 b2, Rust 1.100, Swift 6.4.2): **492 Rust tests passed / 0 failed / 2 ignored**, **11 Swift tests passed / 0 failed (`-warnings-as-errors`)**, `cargo fmt`, strict `cargo clippy --workspace --all-targets -- -D warnings`, `cargo audit` (0 vulnerabilities, 4 allowed transitive unmaintained warnings), and `cargo deny` (`advisories/bans/licenses/sources ok`).
- Documented the complete physical fleet soup-to-nuts test plan (Cloud Relay sole static public IPv4 relay + behind-NAT Ubuntu Desktop (5060ti 16GB, 32GB RAM), Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM), Mac M1 Max (32GB RAM) + cellular Mac M5 Max (128GB RAM) consumer) in [intended-stream-vertical-slice.md](releases/lucid-v0.2/intended-stream-vertical-slice.md#soup-to-nuts-physical-fleet-test-plan--2026-11-22) and recorded the task in [261122_workspace-and-runtime-efficiency.md](tasks/2026-11/261122_workspace-and-runtime-efficiency.md). No v0.2 release gate is promoted until physical multi-network, MLX, and Linux runs produce attributable evidence.

### CI security and test reliability refresh (2026-11-09)

- Updated the affected networking, TLS, Tokio, compression and Wasmtime dependency families within their existing compatible constraints. Plasm now requires Wasmtime/WASI 36.0.20; the lockfile also replaces the yanked chacha20 and spin versions. Fresh `cargo audit` reports zero vulnerabilities and zero yanked packages under the existing policy, with four existing transitive unmaintained warnings. `cargo deny` passes advisories, bans, licenses and sources; no advisory exception was added.
- The existing CI advisory job now has job-scoped `checks: write` so it can publish its result. The independent cargo-deny step runs even when audit fails, unless the workflow was cancelled (`.github/workflows/security.yml:34`). `actionlint` passes.
- Corrected the live-relay loopback test to accept the serving peer's validated idle-timeout `Failed` frame as well as requester-side transport termination. Both outcomes still require bounded termination and server-side cancellation cleanup (`crates/phase-net/src/discovery.rs:4470`).
- Retained diagnostics identified the macOS fixture failure: concurrent subprocesses inherited another test's temporary listening socket. A shared async guard now isolates each macOS fixture scenario through worker teardown (`crates/lucidd/tests/llama_worker.rs:39`). Temporary process-owner diagnostics were removed from the fixture source; raw diagnostic logs remain outside Git.
- Final macOS ARM64 qualification: 460 tests passed / 2 ignored, formatting and strict all-target Clippy passed. Evidence: `target/phase-validation/20261110T014852Z-65053/`; source fingerprint `b10dec2c7273012bb8aca5d354cd779003750c44f1e184573fe6001ecdc86388`. The relay test additionally passed 40 consecutive runs and the backend suite passed 16 consecutive runs with parallel harness scheduling.
- Code checkpoint: `313565e` on `fix/ci-security-and-test-reliability`. These are CI/local qualification updates; physical intended-stream, independent-validator, real MLX, Linux ARM64 and the remaining release gates retain their tracker status.

### Competitive and acceptance preparation refresh (2026-11-07)

- Extended the existing research document with a primary-source competitive map, direct OpenHydra/KwaaiNet comparison, verification-method references, evidence limits and review triggers. Earlier June claims remain historical and explicitly unvalidated for current positioning.
- Updated public/daemon READMEs and mission language to distinguish shipped software, the v0.2 checkpoint, transcript integrity, computation correctness and unqualified privacy goals. Corrected the stale claim that PeerId binding bypasses the submitter allowlist; current inbound code requires authorization and binding.
- Extended the existing trust, whole-model-baseline and physical-test specifications with concrete experiments, method-selection gates, actor commands and cleanup/evidence requirements. No independent correctness validator, tensor scheduler or LUMEN implementation was added.
- Rechecked current host prerequisites over SSH: Cloud Relay has no running Phase actor/4001 listener; historical Apple Silicon host is unreachable; Ubuntu Desktop (5060ti 16GB, 32GB RAM) is Linux/NVIDIA and lacks Phase/backend tooling. These observations do not qualify the physical intended stream or Apple MLX.
- Fresh Rust 1.99 compatibility fixes box internal HTTP error responses and scope generated-code lint annotations to the affected async_trait traits. The existing test port allocator now reserves disjoint whole ranges below standard ephemeral ports, and fixture stderr can be retained for diagnosis. No dependency, authorization or public API contract changed.
- Full workspace follow-up: 460 tests passed / 2 ignored, formatting and strict Clippy passed (`target/phase-validation/20261107T184728Z-43089/`). The installed real llama-server/Gemma smoke passed separately. This is macOS/local evidence, not Linux, MLX or public-network qualification.
- Repeated backend runs remain imperfect: a six-run diagnostic campaign passed five times and failed once with a fixture startup `Address already in use` error. That failure is retained and not waived. Further investigation/public-host setup awaits the AGENTS.md retry/time-budget extension requested from the owner. The initially observed failures remain at `target/phase-validation/20261107T182908Z-24926/`.
- Release status is unchanged: 0 v0.2 milestones complete; physical intended stream and ShardWorker remain blocked; LUMEN remains planned.

### LUCID v0.2 implementation checkpoint APPROVED (2026-08-09; release incomplete)

| Area | Implemented checkpoint | Remaining release gate |
|---|---|---|
| Content | Content-derived CIDs, signed alias/provider records, rollback protection, bounded resumable blob transfer, verified atomic catalog/install, real pull coordinator | Physical multi-GB pull/resume/provider failover and cold third-node resolution |
| Live relay | v2 ordered substream, immediate event delivery, cancellation, backpressure, shared v1/v2 limits/replay cache, exact receipt binding | Physical two-peer first-token/cancellation and 100+ stream resource evidence |
| Reachability | Circuit relay server/client, AutoNAT, rendezvous client/optional-server surfaces, DCUtR, explicit infrastructure roles, path observation and bounded loopback QA | Public rendezvous admission quotas, real consumer NAT, DCUtR upgrade/failure, hostile/VPN network matrix |
| Operations | Hardened user service/config, reusable evidence runner, resource-bounded Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) native qualification, approved independent DigitalOcean foundation topology | Provision/deploy the public node, geographic fleet, DNS/default bootstrap, monitoring and independent clean-host/failure drills |
| Reputation | Private attributable evidence, corruption/retention/compaction, decay/confidence/cold start, operator precedence, bounded deterministic redundancy | Multi-peer divergence/Sybil/load/network-partition acceptance and threat-model approval |
| ShardWorker | Prerequisite evidence/redundancy primitives only | Blocked: partial-tensor determinism/verification study and approved ADR; no worker exists |
| MLX | Pinned runtime/bundle subprocess worker, strict mutation/SSE/cancellation/resource checks, shared receipt/API path | Real Apple Silicon model, peer routing, lifecycle, performance/power acceptance |
| Qualification | macOS ARM64 460 passed/2 ignored; Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) Linux x86_64 release + 450 passed/2 ignored + strict Clippy; isolated HTTP smoke; zero vulnerabilities | Linux ARM64, full physical interoperability/NAT, MLX, rollback, clean-host and claims audit |

The Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) production relay was not upgraded or restarted during qualification. It remained active on PID `106521` with zero restarts; the temporary loopback smoke service was removed and port `11435` closed. Evidence and exact commands are recorded in `tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md` and the authoritative tracker at `releases/lucid-v0.2/README.md`.

### External intended-stream staging APPROVED (2026-08-10; deployment pending)

- Use a DigitalOcean Ubuntu x86_64 host with Reserved IPv4 as the independent public foundation actor. Run the bounded `lucidd --mode infrastructure` service locally on public TCP `4001`; do not redirect Phase traffic to the Sonic DHCP address.
- Terminate TCP `80/443` in Caddy on the public host and proxy only the existing web origins to Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) through Tailscale. Keep LUCID HTTP loopback-only and Ollama private.
- Start at 1 vCPU, 2 GB RAM, and 50 GB disk; build artifacts elsewhere. Resize temporarily for saturation evidence if measurement requires it.
- Use Mac M1 Max (32GB RAM) (M1 iMac, 16 GB) as the Apple Silicon contributor/MLX candidate and an external-network Apple Silicon development machine as requester. Tailscale is an administrative path, not the acceptance data path.
- Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) is being snapshotted before its Ubuntu 26.04 LTS upgrade. Post-upgrade qualification must verify SSH/Tailscale, Caddy, Docker/Ollama, `lucidd`, firewall, and TCP `4001` before it is considered healthy.
- The public daemon currently enables bounded relay and AutoNAT roles but intentionally leaves rendezvous serving off because upstream TTL bounds do not supply required global/per-peer/per-namespace admission quotas (`crates/lucidd/src/main.rs:756-765`). This remains an explicit reachability gate, not a hidden deployment assumption.

---

### Phase Core COMPLETE (May 2026)

The November 2025 monolithic `daemon/` tree has been refactored in place into
seven publishable Rust library crates plus the repositioned Plasm reference
node. No new functionality — every line either moved or was generalized.

**Crates extracted** (lines counted via `find ... -name '*.rs' | xargs wc -l`):

| Crate | Lines | License | Role |
|---|---|---|---|
| `crates/phase-identity` | 502 | Apache-2.0 | Persistent Ed25519 keypair, platform-aware path |
| `crates/phase-net` | 1,405 | Apache-2.0 | libp2p 0.57 / Kademlia / mDNS / Noise+QUIC |
| `crates/phase-manifest` | 649 | Apache-2.0 | `SignedManifest<T>` envelope |
| `crates/phase-receipt` | 468 | Apache-2.0 | `SignedReceipt<T>` + commitment accumulator |
| `crates/phase-protocol` | 1,130 | Apache-2.0 | `JobSpec` + streaming `Worker` trait + `DynWorker` |
| `crates/phase-artifact-server` | 1,981 | Apache-2.0 | Content-addressed HTTP server |
| `crates/plasm` | 5,082 | Apache-2.0 | Reference WASM Phase node (`plasmd` binary) |
| `crates/lucidd` | 985 | AGPL-3.0 | LUCID inference Phase node (in progress; M1 spike) |

Workspace total: ~12.2k lines of Rust under `crates/` plus an additional ~7k lines
across boot scripts, PHP SDK, examples, schemas, and docs.

**Phase Core milestones**:

- [x] M1 — Workspace scaffold (empty crate skeletons, SPDX headers, `cargo build --workspace` green).
- [x] M2 — Extract `phase-net`, upgrade libp2p 0.54 → 0.56 (0.57 not yet on crates.io as of May 2026), generalize peer capabilities.
- [x] M3 — Extract `phase-identity` with on-disk persistent Ed25519 (fixes ephemeral-key bug).
- [x] M4 — `phase-protocol`: streaming `Worker` trait, `JobSpec::{Wasm, Inference}`, `JobStream` + `JobHandle`, `DynWorker` object-safe shim. Trait shape validated against fake streaming worker and real Ollama client before extraction began.
- [x] M5 — Extract `phase-manifest` + `phase-receipt` as generic envelopes; commitment-accumulator chunk hashing for streamed results.
- [x] M6 — Extract `phase-artifact-server` with blob-id keyed layout, range request preserved.
- [x] M7 — Reposition Plasm at `crates/plasm/`, delete top-level `daemon/` (history preserved), add `WasmtimeWorker`, migrate PHP SDK to dual-format signing (legacy + `phase-receipt:v1:`).
- [x] M8 — Verification, docs, daemon removal.

**M8 final state**:

- `cargo build --workspace` clean.
- `cargo test --workspace` — 152 tests passing across the eight crates.
- `cargo clippy --workspace --exclude lucidd --all-targets -- -D warnings` clean (lucidd has one pre-existing `explicit_counter_loop` warning held for the next release per the no-touch constraint on the LUCID crate; see Open Items below).
- `cargo publish --dry-run -p phase-identity` packages cleanly. Path deps across the substrate are pinned to `version = "0.1.0"` so each crate is publish-ready; remaining dry-runs serialize on actual crates.io publication of upstream crates.
- Legacy `daemon/` directory removed from the working tree.
- Top-level README rewritten to describe the new layout and dep graph.
- Memory Bank (`activeContext.md`, `progress.md`, `decisions.md`, `tasks/2026-05/README.md`) updated.

**Open items carried into LUCID**: resolved in the LUCID work below — `crates/lucidd/src/echo.rs:119` `clippy::explicit_counter_loop` was fixed in LUCID M2.

See [memory-bank/releases/phase-core/](releases/phase-core/) for the full release plan.

---

### LUCID Software COMPLETE (May 2026)

The inference flagship was built in a continuation of the same sprint. Eight of nine milestones shipped on May 27; M8 (live two-node demo) is software-ready and hardware-blocked.

**Final workspace state**:

| Crate | Lines | License | Status |
|---|---|---|---|
| `crates/phase-identity` | ~500 | Apache-2.0 | Phase Core M3 |
| `crates/phase-net` | ~2,500 | Apache-2.0 | Phase Core M2 + LUCID M5 (added `get_kad_record`, `/phase/job-relay/1.0.0` protocol, `&self` mutating-API refactor) |
| `crates/phase-manifest` | ~650 | Apache-2.0 | Phase Core M5 |
| `crates/phase-receipt` | ~470 | Apache-2.0 | Phase Core M5 |
| `crates/phase-protocol` | ~1,100 | Apache-2.0 | Phase Core M4 + serde derive on JobEvent for relay |
| `crates/phase-artifact-server` | ~2,000 | Apache-2.0 | Phase Core M6 |
| `crates/plasm` | ~5,000 | Apache-2.0 | Phase Core M7 |
| `crates/lucidd` | ~6,500 | AGPL-3.0-or-later | LUCID M1, M2, M4 (partial), M5, M6, M7 |

**LUCID milestones**:

- [x] **M1** — `crates/lucidd/` scaffold + EchoWorker spike. Real `ollama` CLI v0.24 streamed `dlrow olleh` against EchoWorker via `/api/chat`.
- [x] **M2** — `LlamaCppWorker`. Subprocess supervisor task per loaded model; tokio::select! over child.wait() + 30s /health poll; 3-crash/60s circuit-break with backoff; per-request idle timeout for hang detection; fake-llama-server stub binary (axum, env-var configurable) so tests don't need a real GGUF model. CLI flag `--worker echo|llama-cpp`.
- [ ] **M3** — `MlxWorker`. Deferred to v0.1.1. Apple Silicon test rig required.
- [x] **M4** (demo-sufficient) — Ollama HTTP API on `:11434`. `/api/chat`, `/api/generate`, `/api/tags`, `/api/show`, `/api/version`. NDJSON streaming with terminal `done:true` frame carrying `x_phase_commitment`. **`/api/embeddings` and `/api/pull` deferred to v0.1.1** — out of demo critical path.
- [x] **M5** — Local-or-DHT Router. `RouteVia::{Local, Peer, Refused}`. `X-Lucid-Local-Only` request header parsed; `X-Lucid-Routed-Via` response header set; 503 + reason on Refused. Peer relay via libp2p `request_response::cbor::Behaviour` on `/phase/job-relay/1.0.0` (5min timeout). **Peer-relay is batch (full Vec<JobEvent> ships in one CBOR response) in v0.1; token streaming across the relay is a v0.2 polish target.**
- [x] **M6** — Model Registry on DHT. `SignedModelAdvertisement` (bincode + Ed25519). Key layout: `b"phase/model/" || model_cid` (44 bytes). 5-min TTL refresh task per loaded model; withdraw aborts refresh; Drop cancels all. Persistent identity from phase-identity ensures advertisements survive daemon restart with the same peer_id. `DhtTransport` trait as the seam, with `PhaseNetDhtTransport` wrapping `Arc<Discovery>`.
- [x] **M7** — Policy + auto-pause. Declarative `lucid-policy.toml` (default at `~/.config/lucidd/policy.toml`). Decision order: Manual → OnBattery → ThermalLimit → OutsideTimeWindow → ConcurrencyLimit → ModelNotInAllowlist → Allow. Battery state via the `battery` crate; thermals via `sysinfo`. Config reload via `notify` filesystem watch + SIGHUP. Windows stubs return None (no battery/thermal pauses fire). 24 unit tests cover every decision branch.
- [x] **M8** — **Live two-node end-to-end demo DONE 2026-05-28.** Mac M5 Max (128GB) hosting Qwen3-Next 35B-A3B on Metal; Ubuntu ARM64 in Parallels at <vm-local-ip> running `lucidd --no-local-worker`. `curl localhost:11434/api/chat` from inside the VM routed via Phase DHT to Mac, streamed back NDJSON with `x-lucid-routed-via: peer:ctCUGwkd`. Asciinema recording at `dist/demos/lucid-2node-demo.cast`. Three v0.1 bugs landed during the demo session — see `activeContext.md#three-bugs-the-demo-found`.

### v0.2 substrate prep — first foundation relay (2026-05-28 late evening)

After the LAN demo proved the protocol works, the same session brought the substrate up to WAN-ready and stood up the first 24/7 foundation-operated relay.

| Change | Where |
|---|---|
| `--bootstrap-peer <multiaddr>` actually dials (was a no-op stub from Nov 2025) | `phase-net/src/discovery.rs` |
| `--libp2p-port <N>` (was hardcoded ephemeral) | `lucidd/src/main.rs` |
| IPv6 listen alongside IPv4 (`/ip6/::/tcp/<port>`) | `lucidd/src/main.rs` |
| Persistent identity by default (`NodeIdentity::load_or_create` instead of `::generate`) | `lucidd/src/main.rs` |
| `--identity-path <path>` override | `lucidd/src/main.rs` |
| `--mode {worker,relay}` semantic alias | `lucidd/src/main.rs` |
| New x86_64-linux dist target + README | `dist/lucidd-0.1.0-x86_64-unknown-linux-gnu/` |
| User-level systemd unit for relay mode | `crates/lucidd/systemd/lucidd-relay.service` |

First foundation relay: peer_id `12D3KooWJ6vTjo6yFgEc9YbFWp8hd3JYfpaE2CxhYKvWcPozaNJB`, public mAddr `/ip4/203.0.113.10/tcp/4001/p2p/12D3KooWJ6vTjo6yFgEc...`, running under `systemctl --user lucidd-relay.service` with `Linger=yes`. Connection from a fresh Mac lucidd via `--bootstrap-peer` confirmed in tens of ms.

The full coffee-shop / NAT-traversal story (`libp2p::relay::server::Behaviour` + DCUtR + rendezvous) is the real v0.2 substantive engineering. This session built the prerequisite: a node that other peers can find by name and dial without prior introduction.

**Final workspace verification (post-LUCID M5)**:

- `cargo build --workspace` clean.
- `cargo test --workspace` — **210 tests passing** (was 152 after phase-core; +58 from LUCID M2/M5/M6/M7).
- `cargo clippy --workspace --all-targets -- -D warnings` clean (lucidd's `explicit_counter_loop` from M1 was fixed during M2).
- Real `curl http://localhost:11434/api/chat` returns `X-Lucid-Routed-Via: local` with streaming NDJSON + commitment in terminal frame.

**Honest v0.1 limitations carried forward** (none demo-blocking, all v0.2 targets):
- Peer-relay batch-shaped (no token streaming across the relay).
- No multi-peer retry on first-peer failure.
- Cross-peer name → CID registry not built (Node B needs to know the model name string).
- ~~Peer-served full `SignedReceipt<JobResult>` doesn't propagate back~~ — CLOSED by SEC-05 (security hardening): `JobRelayResponse` now carries the receipt, which is verified + bound consumer-side.
- `/api/embeddings` and `/api/pull` not implemented.
- Policy refuses self-traffic when on battery — needs "self-traffic always allowed" knob for laptop UX.

See [memory-bank/releases/lucid/](releases/lucid/) for the full release plan.

---

### Security Hardening SHIPPED (2026-05-28 → 31; PR #9 merged to `main` `73fa907`, deployed live)

A 5-agent adversarial security audit (`SECURITY-AUDIT-2026-05-28.md`, top of file carries the per-finding remediation table) found sound crypto primitives but an **unenforced trust model**, **20 dependency advisories** (incl. wasmtime sandbox escapes), and a **PHP SDK verification bypass**. The 14-task plan (`memory-bank/plans/security-hardening/`) was executed by an agent team in 5 integration-verified waves, **merged to `main` (PR #9), and deployed to the live Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) foundation relay** (hardened binary, peer id preserved, DNS intact). Validated green on three independent environments (Mac native, Docker cross, vanilla Ubuntu 26.04 ARM64 Ubuntu ARM64 VM box). New standing infra: Ubuntu ARM64 VM clean-room build/test VM (see `activeContext.md`).

| Task | Finding | Fix |
|---|---|---|
| SEC-01 | C1 — `verify()` ≠ authorized (keystone) | allowlist + PeerID-bind gate on lucidd relay + plasm worker; verify() before dispatch; server-side cap clamp |
| SEC-02 | C2 — 20 advisories incl. wasmtime sandbox escape | wasmtime 27→36, hickory 0.24→0.26; `cargo audit` 20→0; hello.wasm byte-identical |
| SEC-03 | C3 — PHP SDK forgeable | removed dual-format downgrade + `local_execution` bypass; pinned key mandatory |
| SEC-04 | H1 — model_id path traversal | confined resolve_model_path; error oracle closed; env_clear |
| SEC-05 | H2 — receipts dropped unverified | verify + bind (job_id/worker-key/commitment); `X-Lucid-Receipt-Verified` header |
| SEC-06 | M1 — inbound DoS | request/response size caps, concurrency semaphore, off-driver execution |
| SEC-07 | M2 — unbounded worker load | model LRU eviction, port tracking |
| SEC-08 | M3 — key-write race | atomic create_new+0600, exclusive publish |
| SEC-09 | M4 — DNS bootstrap trust | cap, /p2p/ pin, fail-closed resolver fallback |
| SEC-10 | M6 — log injection | URI sanitize + cap |
| SEC-11 | L2/L5/L7/L9 hygiene | deny(unsafe)×8, NodeIdentity Debug redaction, streamed ranges, lock-poison recovery |
| SEC-12 | L3/L4 dep hygiene | bincode→postcard (schema v2); transitive unmaintained tracked |
| SEC-00 | process gap | first CI workflow + `cargo audit`/`cargo deny` gate |
| SEC-13 | L6 — name-derived CID | DEFERRED to v0.2 (needs `/api/pull` content layer) |

**Final gate:** 246 tests pass, clippy `-D warnings` clean, `cargo audit` 0 vulnerabilities, `cargo deny check` ok, all 8 crates `#![deny(unsafe_code)]`.

Three dependency advisories documented-and-accepted (`.cargo/audit.toml` + `deny.toml`): 2 hickory-proto reachable only via libp2p-mdns (upstream-pinned, link-local path, no DNSSEC); 1 nix compiled only on freebsd/dragonfly (never built on our targets).

See [memory-bank/plans/security-hardening/](plans/security-hardening/) for the full plan + per-task files.

---

### LUCID v0.1.1 SHIPPED (2026-06-09; PRs #10–#13 merged to `main` `0aefbb2`, Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) redeployed)

The post-security gap-closure sprint. Closed the v0.1.1 feature gaps, then validated on real hardware — which surfaced and fixed three latent bugs the unit tests couldn't see.

| PR | What | Notes |
|---|---|---|
| **#10** | v0.1.1 gaps | `/api/embed` + legacy `/api/embeddings`; multi-peer relay failover (`RouteDecision.fallback_peers`); self-traffic policy (`should_serve_self` — bypasses donation-protection gates, honors only `manual_pause`); `/api/pull` stub (registers a local GGUF); `JobSpec::Embedding` rides the existing `OutputChunk` commitment/receipt machinery (no new `JobResult`); corrected `find_peers_by_model_id` docstring. |
| **#11** | SEC-05 binding made real | Workers now sign receipts with the **node identity** (was a random key → the `worker_pubkey → PeerId` bind always failed, so peer `X-Lucid-Receipt-Verified` could never be `true`). Echo model advertised under `from_model_id` → cross-peer discoverable. Found via the authz demo. |
| **#12** | notify-watcher scoped to the config file | The policy watcher watched the config's *parent dir* and reload-looped on any file change there (~64k/s when a log shared the dir). Now filters events to the config file. Found via the authz demo. |
| **#13** | llama nested `/embedding` parse | The native `llama-server` `/embedding` wraps the pooled vector as `[[...]]`; the parser expected a flat array and returned **zero** vectors. Found via real-GPU validation. |

**Validated on real hardware (2026-06-09):**
- Ubuntu ARM64 VM (ARM64): build + tests + live `/api/embed`·`/api/embeddings`·`/api/pull` against the echo worker.
- M5 Max (Apple Metal): real embeddings via `llama-server --embeddings` + `nomic-embed-text-v1.5` — `/api/embed` → 768-dim vectors, correct semantics (`cos(cat,kitten)=0.74`, `cos(cat,finance)=0.30`).
- Two-node authz demo (Ubuntu ARM64 VM): default-deny **rejects** an unauthorized routed job; escape hatch **accepts** + routes (`X-Lucid-Routed-Via: peer:…`) + `X-Lucid-Receipt-Verified: true`.
- **Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) relay redeployed** to `0aefbb2` (x86_64 cross-build, peer id `12D3KooWJ6vTjo6yFgEc…` preserved, old binary backed up).

**Final gate:** 266 tests pass, clippy `-D warnings` clean, `cargo audit` 0 vulnerabilities, `cargo deny check` ok.

**Deferred (documented):** `--identity-path` under `/tmp` on macOS fails SEC-08's atomic key write (edge case; keys normally live in `~/.config`). v0.2 items unchanged — real network `/api/pull` with content CIDs, token-streaming over the relay, cross-peer content-hashed name index, reputation-hardened receipts, ShardWorker.

See [tasks/2026-06/260609_lucid-v0.1.1-gaps.md](tasks/2026-06/260609_lucid-v0.1.1-gaps.md) and `decisions.md` (2026-06-09).

---

## Release Milestones

### Milestone 1: Local WASM Execution ✅ COMPLETE
**Goal**: Run WASM workloads locally via plasm daemon

**Status**: 5/5 tasks complete (100%)
**Completed**: Nov 2025

| Task | Status | Notes |
|------|--------|-------|
| Initialize repo structure | ✅ DONE | daemon/, php-sdk/, examples/ |
| Implement wasmtime runner | ✅ DONE | Load .wasm, run, capture stdout |
| Define schemas | ✅ DONE | manifest.json & receipt.json |
| Example hello.wasm | ✅ DONE | Reverse string workload |
| PHP client + demo | ✅ DONE | Local transport mode |

**Completed**: See commit `48a0326`

---

### Milestone 2: Peer Discovery ✅ COMPLETE
**Goal**: Enable anonymous node discovery and messaging over DHT

**Status**: 6/6 tasks complete (100%)
**Completed**: Nov 2025

| Task | Status | Notes |
|------|--------|-------|
| Integrate libp2p Kademlia | ✅ DONE | rust-libp2p 0.54 with DHT |
| Advertise capabilities | ✅ DONE | CPU, arch, memory, runtime |
| Job handshake | ✅ DONE | Offer/Accept protocol |
| Noise + QUIC encryption | ✅ DONE | Encrypted transport |
| NAT traversal | ✅ DONE | Awareness + QUIC assist |
| Peer logging | ✅ DONE | Structured discovery events |

**Completed**: See commit `a503c33`

---

### Milestone 3: Remote Execution ✅ COMPLETE
**Goal**: Execute job on discovered node and return result

**Status**: 6/6 tasks complete (100%)
**Completed**: Nov 2025

| Task | Status | Notes |
|------|--------|-------|
| Ed25519 signing | ✅ DONE | Real crypto, not mocks |
| Job protocol | ✅ DONE | JobRequest/JobResult |
| Execution handler | ✅ DONE | Hash verification + signing |
| Async WASM runtime | ✅ DONE | tokio spawn_blocking |
| PHP verification | ✅ DONE | Sodium Ed25519 verify |
| Testing | ✅ DONE | 22 tests passing, live test |

**Completed**: See commit `b57c0b1`

---

### Milestone 4: Packaging & Demo ✅ COMPLETE
**Goal**: Deliver runnable .deb package and example

**Status**: 6/6 tasks complete (100%)
**Completed**: Nov 2025

| Task | Status | Notes |
|------|--------|-------|
| Debian package | ✅ DONE | cargo-deb, 4.6MB .deb |
| systemd service | ✅ DONE | plasmd.service with hardening |
| Install instructions | ✅ DONE | README updated |
| Cross-arch demo | ✅ DONE | docs/cross-architecture-demo.md |
| remote_test.php | ✅ DONE | Enhanced with formatting |
| Build verification | ✅ DONE | 22/22 tests passing |

**Completed**: See commit `a4db1df`

---

### Phase Boot: All Milestones ✅ IMPLEMENTED
**Goal**: Bootable USB/VM for Phase network discovery and WASM execution

**Status**: 7/7 milestones complete (100%)
**Completed**: Nov 2025

| Milestone | Status | Key Deliverables |
|-----------|--------|------------------|
| M1 - Boot Stub | ✅ DONE | Makefile, ESP partition, init script, bootloader configs |
| M2 - Discovery | ✅ DONE | phase-discover binary, mDNS/DHT, network scripts |
| M3 - Verification | ✅ DONE | phase-verify binary, Ed25519, manifest schema |
| M4 - kexec Modes | ✅ DONE | kexec-boot.sh, overlayfs-setup.sh, mode handlers |
| M5 - Packaging | ✅ DONE | USB image builder, QCOW2 builder, release scripts |
| M6 - Plasm Integration | ✅ DONE | plasmd.service, plasm-init.sh, hello-job.sh |
| M7 - Documentation | ✅ DONE | ARCHITECTURE, COMPONENTS, QUICKSTARTS, THREAT-MODEL |

**Stats**: 14 commits, 54 files, 14,395 lines added

**New Binaries**:
- `phase_discover.rs` (270 lines) - Kademlia DHT peer discovery
- `phase_verify.rs` (339 lines) - Ed25519 manifest verification
- `phase_fetch.rs` (348 lines) - Content-addressable artifact fetching

**Completed**: See branch `claude/initial-setup-01JKb73EpTu4mMtekxxUYZD2`

---

### Netboot Provider: All Milestones ✅ COMPLETE
**Goal**: HTTP-based boot artifact provider with DHT/mDNS advertisement

**Status**: 6/6 milestones complete (100%)
**Completed**: Nov 2025

| Milestone | Status | Key Deliverables |
|-----------|--------|------------------|
| M1 - HTTP Server | ✅ DONE | axum server, artifact endpoints, range requests, health/status |
| M2 - Manifest Gen | ✅ DONE | Schema, SHA256 hashing, Ed25519 signing, /manifest.json |
| M3 - DHT/mDNS | ✅ DONE | DHT record publishing, mDNS config, ManifestRecord |
| M4 - CLI | ✅ DONE | `serve`, `provider status`, `provider list` commands |
| M5 - Testing | ✅ DONE | Integration tests, bug fixes, arch aliasing |
| M6 - Documentation | ✅ DONE | Quickstart, architecture, API reference, security |

**Stats**: 2,510 lines Rust (provider module), 3,000 lines documentation

**Provider Module** (`daemon/src/provider/`):
- `server.rs` (504 lines) - HTTP server with axum
- `manifest.rs` (549 lines) - Boot manifest schema
- `artifacts.rs` (286 lines) - Artifact storage with arch aliasing
- `signing.rs` (243 lines) - Ed25519 manifest signing
- `generator.rs` (221 lines) - Manifest generation
- `dht.rs` (142 lines) - DHT record types
- `mdns.rs` (222 lines) - mDNS service config
- `metrics.rs` (113 lines) - Request metrics
- `config.rs` (176 lines) - Provider configuration

**New CLI Commands**:
- `plasmd serve` - Start boot artifact provider
- `plasmd provider status` - Query provider status
- `plasmd provider list` - List available artifacts

**HTTP Endpoints**:
- `GET /` - Provider info
- `GET /health` - Health check (200/503)
- `GET /status` - Detailed status with metrics
- `GET /manifest.json` - Boot manifest
- `GET /:channel/:arch/manifest.json` - Channel-specific manifest
- `GET /:channel/:arch/:artifact` - Download artifact (with Range support)

---

## Overall Progress

**Phase Open MVP**: 23/23 tasks (100%) ✅ **MVP COMPLETE**
**Phase Boot**: 7/7 milestones (100%) ✅ **IMPLEMENTED**
**Netboot Provider**: 6/6 milestones (100%) ✅ **COMPLETE**

```
Phase Open MVP:
Milestone 1: ██████████  5/5  (100%) ✅
Milestone 2: ██████████  6/6  (100%) ✅
Milestone 3: ██████████  6/6  (100%) ✅
Milestone 4: ██████████  6/6  (100%) ✅
            ──────────────────
Total:       ██████████  23/23 (100%) ✅ COMPLETE

Phase Boot (Consumer):
M1 Boot Stub:  ██████████  (100%) ✅
M2 Discovery:  ██████████  (100%) ✅
M3 Verify:     ██████████  (100%) ✅
M4 kexec:      ██████████  (100%) ✅
M5 Packaging:  ██████████  (100%) ✅
M6 Plasm:      ██████████  (100%) ✅
M7 Docs:       ██████████  (100%) ✅
            ──────────────────
Total:       ██████████  7/7 (100%) ✅ IMPLEMENTED

Netboot Provider (Server):
M1 HTTP Server:  ██████████  (100%) ✅
M2 Manifest:     ██████████  (100%) ✅
M3 DHT/mDNS:     ██████████  (100%) ✅
M4 CLI:          ██████████  (100%) ✅
M5 Testing:      ██████████  (100%) ✅
M6 Docs:         ██████████  (100%) ✅
            ──────────────────
Total:       ██████████  6/6 (100%) ✅ COMPLETE
```

---

## Recent Completions

### 2025-11-29: Console Output Breakthrough - Real Hardware Boot Success!
- ✅ **klog() discovery**: Writing to `/dev/kmsg` shows output on console when stdout fails
- ✅ **All 8 init stages complete**: Mount → Parse → Modules → Console → Network → Shell
- ✅ **Shell running**: BusyBox prompt visible on 2009 MacBook hardware!
- ✅ **Shell crash fix**: `exec /bin/sh` caused kernel panic; fixed with background spawn + init loop
- ✅ **Kernel/module mismatch solved**: Must use matching kernel+modules (Alpine 6.12.59)
- ✅ **USB storage modules added**: scsi_mod, ohci_hcd, ehci_hcd, usb_storage, uas, sd_mod (20 modules total)
- 🔄 **USB mount pending**: Modules load but USB not appearing yet (may need more dependencies)
- 🔄 **Keyboard input pending**: Shell runs but tty not connected to keyboard

**Key Technical Discoveries**:
1. `exec >/dev/console` freezes system - let kernel handle routing
2. EFI boot loads kernel to RAM, USB "disappears" - needs modules to reappear
3. 2009 Mac uses OHCI (USB 1.1) controller - needs ohci_hcd + ohci_pci
4. Module load order matters: scsi_mod → USB HCD → usb_storage → sd_mod

**klog() Pattern** (shows in kernel log):
```bash
klog() { echo "<6>PHASE_BOOT: $1" > /dev/kmsg 2>/dev/null || true; }
```

### 2025-11-29: Console Logging Hardening + x86_64 QEMU Verification
- ✅ Added aggressive console/earlyprintk params and init-time logging to `/run/phase-init.log` with periodic sync to ESP; retries mounting PHASEBOOT up to 5x `boot/initramfs/init:150-183,561-600`.
- ✅ Confirmed Phase Boot boots cleanly in QEMU x86_64 with Alpine 6.12.59-lts kernel using `initramfs-x86_64.img`; shell reachable over serial (`-serial mon:stdio`) with logs present.

### 2025-11-28: Real Hardware Boot - Extensive Testing
- ✅ **Target**: 2009 MacBook (MacBook5,2) with 32-bit EFI / 64-bit CPU
- ✅ **Kernel boots**: Fedora 6.11.6-200.fc40.x86_64 loads and runs
- ✅ **Hardware detected**: USB, Bluetooth, Keyboard, Trackpad, IR Receiver, iSight
- ✅ **32-bit EFI**: Added `BOOTIA32.EFI` for older Macs (2006-2009)
- ✅ **GRUB fix**: Added `search --set=root --file /vmlinuz` for partition discovery
- ✅ **Static busybox**: Rebuilt initramfs with busybox-static
- ✅ **Cross-compile fix**: Docker `--platform linux/amd64` for x86_64 binaries
- ✅ **macOS USB workflow**: Fast copy/sync/eject commands documented
- 🔄 **Console output**: Kernel runs, init executes, but no visible output (framebuffer issue)

**Technical Discoveries**:
1. Docker on Apple Silicon defaults to ARM64 - must use `--platform linux/amd64`
2. Error -8 (ENOEXEC) = wrong architecture binary
3. Error 0x00007f00 = exit code 127 (command not found)
4. busybox-static lacks `cttyhack` applet
5. System is alive (responds to USB events) even without console output

**macOS USB Quick-Update Command**:
```bash
# One-liner: wait for USB, copy, sync, eject
for i in 1 2 3 4 5; do [ -d /Volumes/PHASEBOOT ] && cp build/fedora-initramfs-x86_64.img /Volumes/PHASEBOOT/initramfs.img && sync && diskutil eject disk21 && break; sleep 2; done
```

### 2025-11-27: x86_64 USB Boot Image Complete!
- ✅ **Fedora x86_64 kernel**: 6.11.6-200.fc40.x86_64 (16MB) with kexec support
- ✅ **Hybrid USB image**: 128MB BIOS (syslinux) + UEFI (GRUB) boot
- ✅ **x86_64 initramfs**: 644KB with virtio modules (failover, net_failover, virtio_net)
- ✅ **Provider artifacts**: `/tmp/boot-artifacts/stable/x86_64/` ready
- ✅ **Boot modes**: Internet, Local, Private in boot menu

**Files Created**:
- `boot/build/phase-boot-x86_64.img` - 128MB hybrid USB image
- `boot/build/fedora-initramfs-x86_64.img` - 644KB x86_64 initramfs

**Write to USB**: `sudo dd if=boot/build/phase-boot-x86_64.img of=/dev/sdX bs=4M`

### 2025-11-27: AUTO-KEXEC PIPELINE COMPLETE!
- ✅ **Bug fix**: Fixed `kexec -s -l` to `kexec -l` (legacy syscall works on ARM64)
- ✅ **Auto-kexec working**: Boot with `phase.provider=URL` triggers automatic fetch and kexec
- ✅ **No manual intervention**: Full pipeline runs unattended
- ✅ **Fresh boot confirmed**: `dmesg` shows `[0.000000]` after auto-kexec

**Fully Automated Flow**:
```
Boot → Modules load → DHCP → Fetch manifest/kernel/initramfs → kexec -l → kexec -e → FRESH BOOT!
```

### 2025-11-27: KEXEC WORKING - Full Self-Hosting Loop Proven!
- ✅ **Fedora kernel works**: 6.11.6-200.fc40.aarch64 (18MB) boots in QEMU ARM64
- ✅ **Virtio modules load**: failover → net_failover → virtio_net (212KB total)
- ✅ **kexec_load_disabled=0**: Fedora kernel allows kexec syscall
- ✅ **kexec SUCCESSFUL**: Fresh boot confirmed via `dmesg` timestamp [0.000000]
- ✅ **Memory requirement**: 1GB RAM needed (512MB causes OOM during kexec load)
- ✅ **Fedora initramfs**: boot/build/fedora-initramfs.img with multi-kernel module support

**Complete Self-Hosting Loop Proven**:
```
Boot Fedora → Network up → wget kernel from plasmd → kexec -l → kexec -e → FRESH BOOT!
```

**The Dream is Real**: Boot from network → Run plasmd serve → Others boot from you → They serve others

### 2025-11-27: Phase Boot Auto-Fetch Pipeline Complete
- ✅ **phase.provider=URL**: Direct provider specification via kernel cmdline
- ✅ **fetch_and_boot()**: Auto-downloads manifest, kernel (11.4MB), initramfs (1.8MB)
- ✅ **DTB handling**: Extracts /sys/firmware/fdt, zeros kaslr-seed via fdtput
- ✅ **kexec segments**: All 4 segments prepared correctly
- ~~⚠️ **kexec syscall blocked**~~: ✅ FIXED with Fedora kernel!
- ✅ **New initramfs tools**: kexec (199KB), fdtput (67KB), libfdt, musl libc
- ✅ **Initramfs size**: 1.8MB (was 1.1MB, +700KB for kexec tooling)

### 2025-11-27: Netboot Provider Complete (M1-M6)
- ✅ **M1 - HTTP Server**: axum-based server, artifact endpoints, range requests, health/status
- ✅ **M2 - Manifest Generation**: BootManifest schema, SHA256 hashing, Ed25519 signing
- ✅ **M3 - DHT/mDNS**: ManifestRecord for DHT, mDNS service config, discovery integration
- ✅ **M4 - CLI**: `plasmd serve`, `provider status`, `provider list` commands
- ✅ **M5 - Testing**: Integration tests, arch aliasing (arm64↔aarch64), CLI bug fixes
- ✅ **M6 - Documentation**: Quickstart, architecture, API reference, troubleshooting, security
- ✅ **Stats**: 2,510 lines Rust, 3,000 lines docs, 80 tests passing

**Self-Hosting Loop Now Possible**:
```
Boot from DHT → Run plasmd serve → Advertise to DHT → Serve others
```

### 2025-11-26: Phase Boot Complete (M1-M7)
- ✅ **M1 - Boot Stub**: Makefile (540 lines), ESP partition, init script (325 lines)
- ✅ **M2 - Discovery**: phase-discover binary, network scripts (net-init.sh, net-wired.sh)
- ✅ **M3 - Verification**: phase-verify binary, manifest schema (133-line JSON schema)
- ✅ **M4 - kexec Modes**: kexec-boot.sh (301 lines), overlayfs-setup.sh (353 lines)
- ✅ **M5 - Packaging**: build-usb-image.sh (396 lines), build-qcow2.sh (257 lines)
- ✅ **M6 - Plasm Integration**: plasmd.service, hello-job.sh (218 lines)
- ✅ **M7 - Documentation**: 6 comprehensive docs totaling ~6,000 lines
- ✅ **Stats**: 14 commits, 54 files, 14,395 lines of code

### 2025-11-09: Library + Binary Pattern Refactor
- ✅ Transformed daemon to standard Rust library + binary structure
- ✅ Created src/lib.rs with comprehensive public API exports
- ✅ Eliminated all 27 compiler warnings (27→0)
- ✅ Removed ALL `#[allow(dead_code)]` suppressions
- ✅ Zero performance overhead, zero build time increase
- ✅ Documented pattern in quick-start.md for future reference
- ✅ Fixed duplicate signing_key storage in Discovery struct
- ✅ 22/22 tests still passing with clean architecture

### 2025-11-09: Milestone 4 Complete - Packaging & Demo
- ✅ Debian package created with cargo-deb (4.6MB .deb)
- ✅ systemd service file with security hardening
- ✅ Comprehensive installation instructions in README
- ✅ Cross-architecture demo documentation
- ✅ Enhanced remote_test.php with formatted output
- ✅ Build verification: 22/22 tests passing, clean builds
- ✅ Apache 2.0 LICENSE added
- ✅ **MVP COMPLETE: All 23 tasks done**

### 2025-11-09: Milestone 3 Complete - Remote Execution
- ✅ Real Ed25519 signing with ed25519-dalek (replaced mock signatures)
- ✅ Job protocol (JobRequest/JobResult with base64 serialization)
- ✅ ExecutionHandler with module hash verification and signing
- ✅ Async WASM runtime using tokio::spawn_blocking
- ✅ PHP Crypto class with sodium Ed25519 verification
- ✅ WASI preview1 support for WASM stdio
- ✅ execute-job CLI command for testing
- ✅ 22 tests passing, live execution test successful
- ✅ Performance: ~235ms total (233ms execution + <1ms signing)

### 2025-11-09: Milestone 2 Complete - Peer Discovery
- ✅ Integrated rust-libp2p 0.54 with Kademlia DHT
- ✅ Capability-based peer discovery (arch, CPU, memory, runtime)
- ✅ Job handshake protocol (Offer/Accept/Reject)
- ✅ Noise + QUIC encrypted transport
- ✅ NAT traversal awareness with QUIC assist
- ✅ Structured logging of peer events
- ✅ 15 tests passing (3 new protocol tests)
- ✅ Updated to latest dependencies (wasmtime 27, libp2p 0.54, thiserror 2.0)

### 2025-11-08: Milestone 1 Complete - Local WASM Execution
- ✅ Rust workspace with daemon/, php-sdk/, examples/
- ✅ Wasmtime-based WASM runtime with resource limits
- ✅ Manifest and receipt JSON schemas
- ✅ Hello.wasm example (string reversal)
- ✅ PHP client SDK with local execution
- ✅ 12 tests passing

### 2025-11-08: Foundation & Planning
- ✅ Created Memory Bank structure
- ✅ Documented architecture patterns
- ✅ Defined technology stack
- ✅ Planned all 23 MVP tasks
- ✅ Established AGENTS.md workflow

---

## Key Metrics

### Code Quality (Target)
- Test Coverage: >80%
- Lint Warnings: 0
- Build Time: <30s (release build)

### Performance (Target)
- WASM Load Time: <10ms
- Execution Overhead: <5% vs. native
- Peer Discovery Time: <5s

### Documentation
- Memory Bank Files: 9/9 core files (100%)
- Task Documentation: 25/23 completed (Milestone 1, 2 & 3 docs created)
- API Documentation: 0% (not started)

---

## Timeline

```
Nov 2025: ██████████ Milestone 1 (Local WASM) ✅
Nov 2025: ██████████ Milestone 2 (Peer Discovery) ✅
Nov 2025: ██████████ Milestone 3 (Remote Execution) ✅
Nov 2025: ██████████ Milestone 4 (Packaging & Demo) ✅
```

**Note**: All 4 milestones completed in November 2025, significantly ahead of schedule. Quality over speed maintained throughout.

---

## Velocity & Burn-Down

### Sprint Velocity (Tasks/Week)
- Current Sprint: TBD (first sprint)
- Historical Average: N/A (no data yet)

### Estimated Completion
- Milestone 1: 2-3 weeks (5 tasks)
- Milestone 2: 3-4 weeks (6 tasks)
- Milestone 3: 3-4 weeks (6 tasks)
- Milestone 4: 2-3 weeks (6 tasks)

**Total MVP Estimate**: 10-14 weeks (assuming part-time development)

---

## Version History

| Version | Date | Milestone | Status |
|---------|------|-----------|--------|
| 0.1 | 2025-11-08 | Planning | ⚙️ In Progress |

---

## Next Review Date

**Date**: After the DigitalOcean deployment and Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) post-upgrade audit
**Agenda**:
- Record the public foundation PeerId/address, service version, firewall, and health evidence.
- Record Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) upgrade/recovery evidence without overwriting its identity.
- Run or schedule the external requester → public relay → Mac M1 Max (32GB RAM) contributor acceptance matrix.
- Update milestone counts only when the tracker acceptance criteria and human approval gates pass.

---

**Progress is tracked weekly. Major features update this file upon completion.**
