# Phase & LUCID

**Private, peer-to-peer AI on hardware you trust — built on an open verifiable compute protocol.**

- **Phase** is a workload-neutral, Apache-2.0 peer-to-peer substrate (`libp2p 0.57`, Ed25519 identities, signed job manifests, streaming execution receipts, and content-addressed blob transfer) with no accounts, no billing, and no vendor lock-in.
- **LUCID** (`lucidd` + Desktop app, AGPL-3.0-or-later) is the GPU inference flagship built on Phase. It runs open-weight models locally or across friends you explicitly invite, speaks both the standard Ollama API (`/api/*`) and OpenAI `/v1/chat/completions` (with native tool calling) on `127.0.0.1`, and verifies signed Ed25519 receipts on every reply.

**Website & Full Documentation:** [msitarzewski.github.io/phase](https://msitarzewski.github.io/phase/) · **[Download & Releases](https://github.com/msitarzewski/phase/releases)** · **[60-Second Quickstart](docs/friends-and-family-quickstart.md)** · **[Open WebUI, Pi & OpenCode](site/help/apps-and-agents.md)** · **[HTTP API](site/help/http-api.md)** · **[Network Protocols](site/help/protocols.md)**

![Live 81 GB DeepSeek-V4-Flash chat and Activity Monitor topology flowchart across 3 heterogeneous GPUs (Apple Silicon Metal 34L + Linux NVIDIA CUDA 3L + Apple Silicon Metal 6L) over zero-SSH Noise-encrypted /phase/shard-rpc/1.0.0](site/static/deepseek-3gpu-live.jpg)

*Live 81 GB `deepseek-v4-flash:0731` running across 3 heterogeneous GPUs (`Local Metal 34L` + `Helper 1 CUDA 3L` + `Helper 2 Metal 6L` = `27/27` slices, `121.5 GiB` pool) in LUCID Desktop Chat + Activity Monitor over zero-SSH Noise-encrypted `/phase/shard-rpc/1.0.0` (`94.5 MiB/s` wired CUDA weight transfer, `2.31 s` warm TTFT, `8.2–8.6 tok/s` verified decode).*

---

## Install in 60 seconds

Every GitHub Release ships a unified `SHA256SUMS.txt` verified fail-closed before unpacking, and both LUCID Desktop (**Settings → Software Updates** / top-bar **Update** pill) and the CLI (`lucidd update`) support verified updates. Latest beta download: **`v0.2.0-rc27`** (adds **Multimodal Vision**—automatic `mmproj` projector detection, **Vision** model badges, **drag-and-drop & `Cmd+V`/`Ctrl+V` screenshot paste** with auto-compression for local + Trusted Circle peer analysis, and strict PNG/JPEG/WebP/GIF magic-byte validation—plus **Windows AMD Radeon & Intel Arc Vulkan GPU support** and Windows file-sync hardening contributed by `@scottconverse`; building on `v0.2.0-rc26` searchable chat history & GUI Tools/Skills/MCP Hub and `v0.2.0-rc25` offline Markdown/KaTeX/Mermaid/HTML chat rendering).

- **macOS Apple Silicon (Desktop `.dmg` + CLI):** Download `LUCID_0.2.0_aarch64.dmg` from [Releases](https://github.com/msitarzewski/phase/releases), or run:
  ```bash
  curl -fsSL https://raw.githubusercontent.com/msitarzewski/phase/main/scripts/install-lucid.sh | bash -s -- --app
  ```
- **Linux (`x86_64` & `aarch64`, Desktop `.deb` + CLI):** Install the `.deb` from [Releases](https://github.com/msitarzewski/phase/releases), or install the CLI (baseline `x86-64`, zero AVX2/BMI2 requirements):
  ```bash
  curl -fsSL https://raw.githubusercontent.com/msitarzewski/phase/main/scripts/install-lucid.sh | bash
  ```
- **Windows x86_64 (Desktop `.exe` + CLI):** Download the signed `LUCID-<version>-x86_64-pc-windows-msvc-setup.exe` from [Releases](https://github.com/msitarzewski/phase/releases) (per-user install, zero UAC prompt, registers `lucid://` & `.lucidinvite`). Or use PowerShell (compatible with Windows PowerShell 5.1 on Windows 11 Home and PowerShell 7; add `-Silent` for unattended setup, or omit `-Desktop` for standalone `lucidd.exe`):
  ```powershell
  Invoke-WebRequest -UseBasicParsing -Uri https://raw.githubusercontent.com/msitarzewski/phase/main/scripts/install-lucid.ps1 -OutFile .\install-lucid.ps1
  powershell -NoProfile -ExecutionPolicy Bypass -File .\install-lucid.ps1 -Desktop
  ```

See [site/help/install.md](site/help/install.md) for auto-updates, manual checksum verification, offline installs, and building from source.

---

## What LUCID does (simple on the surface, deep underneath)

| Capability | Plain-English Summary | Deep Dive |
|---|---|---|
| **Built-in Chat, Vision, Rich Parsers & History** | Full-window Chat-first Consumer UI (Simple Mode) & Power Console with **Multimodal Vision** (`Vision` badges, drag-and-drop & `Cmd+V`/`Ctrl+V` screenshot paste, auto-compression for local + remote peers), offline **Markdown**, **KaTeX math**, **syntax-highlighted code**, **Mermaid diagrams**, sandboxed **HTML/SVG previews**, collapsible **`<think>`** traces, **opt-in searchable local chat history** (RAM-only in Tor/TailsOS), fair FIFO **Prompt Queue**, and **8K–256K Context Window** + `q8_0` KV cache. | [First chat](site/help/first-chat.md) · [Operator policy](site/help/operator-policy.md) |
| **GUI Tools, Skills, Visual MCP & Coding Agents** | Zero-JSON **Tools & Skills Hub** right inside Chat (built-in **Tor `.onion` DuckDuckGo Search & Fetch**, Calculator, Date/Time, OS-picker Local Folder Reader, `/slash` Skills + `SKILL.md` import, and visual **Stdio MCP Connector** with 1-click app import & receipt-verified approval cards); plus **Open WebUI**, **Pi**, **OpenCode**, and **Hermes** over `/api/chat` & `/v1/chat/completions`. | [Apps, MCP & Agents](site/help/apps-and-agents.md) · [HTTP API](site/help/http-api.md) |
| **Activity Monitor (`Metrics \| Flow`)** | Available in both Power & Simple Mode: floating live HUD with live topology map (`Local Client / Circle Client → LUCID Coordinator → This Device + Helpers`), animated inbound & outbound connectors, path badges, slice counts & quorum pills, queue counters, and strictly metadata-only privacy (zero prompts, replies, PeerIds, or IPs). | [Activity Monitor](site/help/first-chat.md#watching-live-traffic-with-activity-monitor) · [HTTP API](site/help/http-api.md) |
| **Default-Deny Private Circles** | Serving is off by default (`providing_enabled = false`). Share access via single-use `lucid://join/...` links or `.lucidinvite` files; uninvited peers are refused automatically. | [Joining a circle](site/help/first-chat.md#joining-a-trusted-circle) |
| **Safe GPU Sharing & Verified Updates** | Hot-reloadable `policy.toml` (+ `SIGHUP`) auto-pauses remote jobs on battery, over thermal ceiling, outside your hours, or above concurrency caps—while your own prompts keep reserved queue slots. In-app **Software Updates** and `lucidd update` verify SHA-256 + OS signatures. | [Operator policy](site/help/operator-policy.md) · [Install & updates](site/help/install.md#keeping-lucid-up-to-date) |
| **Fast Restarts, Discovery & P2P Pull** | Read-only discovery of Ollama and LM Studio GGUFs, signed GGUF hash caching so restarts never re-hash 27 GB models, SHA-256-pinned `llama.cpp b12651`, and resumable `/phase/blob/1.0.0` P2P model downloads with whole-file SHA-256 verification. | [Models & sharing](site/help/models-and-sharing.md) |
| **Hardened GPU Backends** | `llama.cpp` (Metal, CUDA, ROCm, Vulkan, CPU) with per-spawn 256-bit `LLAMA_API_KEY`, cross-tenant KV-cache stripping (`--no-cache-prompt --cache-ram 0 --cache-reuse 0`), `180s` prefill / `30s` idle watchdogs, deferred LRU eviction, and honest `/api/ps` residency; plus Apple Silicon `MLX` and dev `echo` workers. | [Workers & backends](site/help/workers-and-backends.md) |
| **Tier-1 GPU Pooling (Slice Quorum)** | Automatic **Discrete Slice Quorum** (~3 GiB uniform slices, quorum-gated `/api/tags` & `/v1/models` with `503 + Retry-After: 5`, local-first fewest-helpers packing, `Auto`/explicit helper memory caps, idle-only repacking + manual **Rebalance**) over Noise-encrypted `/phase/capacity-offer/1.0.0` & `/phase/shard-rpc/1.0.0`, auto-managed SHA-256-pinned `ggml-rpc-server`, and fail-fast attach checks. | [Trusted-Circle sharding](site/help/trusted-circle-sharding.md) |
| **Self-Healing Roaming, Relays & Tor** | Dual QUIC + TCP listeners, `15s` ping keepalives, self-healing relay reservations, automatic direct-path pruning, LAN discovery provenance, one-command unprivileged Linux Cloud Relay (`scripts/setup-cloud-relay.sh`), and TailsOS/Tor guidance. | [Cloud Relay & Roaming](site/help/cloud-relay-and-privacy.md) |
| **Verifiable Substrate & Protocols** | Eight `/phase/*` libp2p protocols, ten Kademlia DHT namespaces, Ed25519 `SignedManifest`/`SignedReceipt` + streaming `CommitmentAccumulator`, and `plasmd` WASM reference node. | [Protocols](site/help/protocols.md) · [Cryptography](site/help/cryptography-and-receipts.md) |

---

## Current status (reviewed 2026-12-03)

- **Phase Core** — **shipped.** Six publishable Apache-2.0 crates (`phase-identity`, `phase-net`, `phase-manifest`, `phase-receipt`, `phase-protocol`, `phase-artifact-server`) plus the `plasm` WASM reference node, all with `#![deny(unsafe_code)]`.
- **LUCID v0.1 / v0.1.1** — **shipped & security-hardened.** Default-deny authorization, Ed25519 `PeerId` binding, four-way receipt verification, `libp2p 0.57` / `wasmtime 36 LTS` / `hickory 0.26`, and `cargo audit` / `cargo deny` CI gates.
- **LUCID v0.2 beta (`Friends & Family`)** — **active physical multi-OS qualification (dual-signed macOS/Windows/Linux Desktop + CLI).**
  - **Published in `v0.2.0-rc22`–`v0.2.0-rc27`:** **Multimodal Vision** (automatic `mmproj` projector discovery/staging, **Vision** model badges across Desktop, `/api/show`, and `/v1/models`, drag-and-drop + `Cmd+V`/`Ctrl+V` screenshot paste with auto-compression for local & Trusted Circle peer relays, 1-click Vision model switch banner, and strict PNG/JPEG/WebP/GIF magic-byte validation); **Windows AMD Radeon & Intel Arc Vulkan GPU runtime** + Windows file-sync fix (community PRs #18 & #19 by `@scottconverse`); **Chat-first Consumer UI & Simple Mode** for Client Mode & Tor/TailsOS devices; **Activity Monitor in Simple Mode + live inbound `Circle Client` telemetry**; **offline-first rich chat rendering** (GFM Markdown, KaTeX LaTeX math, `highlight.js` code blocks, lazy-loaded Mermaid diagrams, air-gapped sandboxed HTML/SVG previews, collapsible `<think>` blocks); **opt-in searchable local chat history** (RAM-only enforced in Tor/TailsOS); and a zero-JSON **GUI Tools & Skills Hub** with built-in **Tor `.onion` DuckDuckGo Web Search & Fetch**, OS-picker Local Folder Reader, visual `/slash` Skills + `SKILL.md` import, visual **Stdio MCP Connector** (+ 1-click import from Claude Desktop, Cursor, Antigravity), and receipt-verified inline **Tool Approval Cards**.
  - **Published in `v0.2.0-rc19`:** **Security dependency update (`snow 0.10.3`)** clearing `RUSTSEC-2026-0626` (and dropping the obsolete `RUSTSEC-2026-0620` ignore, 0 vulnerabilities across `cargo audit` and `cargo deny`) + **`4096` default output tokens** across Ollama, OpenAI, `llama.cpp`, and `MLX`; **Pool-Aware Models & 3-GPU 81 GB Sharding** (live GPU Pool Bar, `Fits in pool` filter, `Local First | Spread Across GPUs` live slice distribution, `Pause GPU slicing on cellular/relayed` roaming guard, and single-source-of-truth quorum fit across Models, Cluster, and Chat); **two-tier memory budget ceiling** (conservative `Auto` at 65% Metal / 80% CUDA minus 1 GiB, explicit Allocation / Helper Budget slider honored up to 75% Metal / 90% CUDA); **automatic 10-minute idle model unload** (`watch_idle_models()`) freeing local and remote helper GPU memory; **macOS AC-power idle sleep guard** (`AcSleepGuard` keeping plugged-in Mac helpers awake while sharing/clustering, releasing immediately on battery or pause); **`TCP_NODELAY` + `256 KiB` shard-RPC splice buffers** + `900s` sharded cold-load timeout + clear helper/local GPU OOM Chat diagnostics; **256 KiB buffered GGUF header scanner** + `qwen3vl` incompatibility guard + multi-model `lucidd opencode`/`pi` launchers; **fail-closed native `--tor-socks5` & v3 `.onion` routing** (zero-`unsafe` RFC 1928/1929 transport + TailsOS Join-Only mode); and **Apple HIG Desktop polish** (Light/Dark/System theming, zero emojis / crisp outline SVGs, rounded transparent menubar popover, transparent Activity Monitor titlebar with centered `Flow | Metrics`, sticky modal headers/footers + `Esc`, inline Join errors, and flush edge-to-edge Chat sheet).
  - **Verified on physical hardware:** **Run #16 — First live 81 GB `deepseek-v4-flash:0731` chat sharded across 3 heterogeneous cross-OS, cross-vendor GPUs** (Mac M5 Max Metal `34/43L` + Ubuntu Desktop RTX 5060 Ti CUDA 12.8 `3/43L` + Mac M1 Max Metal `6/43L`, `27/27` slices, `121.5 GiB` live pool) over zero-SSH Noise-encrypted `/phase/shard-rpc/1.0.0`, hitting **`94.5 MiB/s` (~755 Mbps)** wired CUDA weight streaming, **`2.33 s` warm TTFT / `8.2 tok/s`** decode (`67 tokens` in `10.55 s`), live Open WebUI streaming, two live-verified `600s` automatic idle unloads, and live `AcSleepGuard` verification; `126/126` (`100%`) remote peer-verified Ed25519 receipts across live WAN/relay/LAN runs; **NVIDIA RTX 5060 Ti 16 GB CUDA 12.8** (`50.9 tok/s` `c=2`, `30.0 tok/s` @ `160 ms` TTFT `c=1`); **3-GPU sliced `gemma-4-12B`** (`37.5 tok/s` `c=4`); `10.18 GB` P2P pull with interrupt & exact-offset resume; Apple Silicon MLX at `71.3 tok/s` (`124 ms` TTFT) over Cellular + VPN + Cloud Relay and `98.0 tok/s` combined 2-Mac burst; empirical KV-cache isolation verification; baseline `x86-64` zero-`SIGILL` run on 2012 Ivy Bridge; **Apple Developer ID notarized & stapled macOS builds**; and **Azure Artifact Signed Windows Desktop & CLI releases via zero-secret GitHub OIDC**.
  - **Honest open gates before v0.2.0 final:** public rendezvous registration quotas, independent correctness-evidence validator seam, Linux ARM64 VM qualification, multi-site relay redundancy, and zero-push helper disk cache pre-seeding via `SignedFragmentManifest`.
  - **Honest security boundaries:** Receipts prove attributable output integrity (`PeerId` + exact streamed bytes), not hidden weight quantization; serving peers see plaintext prompts (use `X-Lucid-Local-Only: true` for local-only prompts); Tier-1 GPU pooling carries SSH-equivalent peer trust and Tier-2 `UntrustedSpotChecked` sharding remains fail-closed.

See the [authoritative v0.2 tracker](memory-bank/releases/lucid-v0.2/README.md) and [physical fleet progress report](memory-bank/releases/lucid-v0.2/fleet-progress-report.md).

---

## Repository structure

```text
phase/
├── Cargo.toml                     # Workspace root (edition 2021, rust-version 1.88)
├── apps/
│   └── lucid-desktop/             # Cross-platform Tauri v2 + Svelte 5 app (macOS .dmg, Linux .deb, Windows .exe)
├── crates/
│   ├── phase-identity/            # Persistent Ed25519 identity (0600)          Apache-2.0
│   ├── phase-net/                 # libp2p 0.57, Kademlia, Relay v2, /phase/*   Apache-2.0
│   ├── phase-manifest/            # Generic SignedManifest<T>                   Apache-2.0
│   ├── phase-receipt/             # Generic SignedReceipt<T>                    Apache-2.0
│   ├── phase-protocol/            # Worker trait, JobSpec, CommitmentAccumulator Apache-2.0
│   ├── phase-artifact-server/     # Content-addressed HTTP Range server         Apache-2.0
│   ├── plasm/                     # Reference WASM node (plasmd) + Phase Boot   Apache-2.0
│   └── lucidd/                    # LUCID GPU inference daemon (lucidd)         AGPL-3.0-or-later
├── site/                          # GitHub Pages landing page, releases & searchable help/API docs
├── scripts/
│   ├── build_site.py              # Builds & verifies _site/ via pandoc (links, anchors, opsec)
│   ├── install-lucid.sh           # Verified macOS & Linux installer
│   ├── install-lucid.ps1          # Verified Windows x86_64 installer
│   ├── setup-cloud-relay.sh       # One-command unprivileged Linux Cloud Relay setup
│   ├── sign-macos-release.sh      # Local Mac Keychain Developer ID + notarization + staple
│   ├── sign-windows-binary.ps1    # Shared CI + local Azure Artifact Signing script
│   └── phase-validate.sh          # Fingerprinted build/test/security/release validation harness
├── docs/                          # Quickstart, Tor/Tails, and platform guides
└── memory-bank/                   # Architecture decisions, mission, release trackers & fleet logs
```

---

## Build and run from source

```bash
# Build and test all 8 workspace crates
cargo build --workspace --locked
cargo test --workspace --locked

# Run LUCID with the GPU-less echo worker (no model required)
cargo run -p lucidd -- --mode worker --worker echo
curl -s http://127.0.0.1:11434/api/embed -d '{"model":"echo","input":["hello","world"]}'

# Run LUCID with real GGUF inference via llama.cpp
cargo run -p lucidd -- --mode worker --worker llama-cpp \
  --model-dir ~/Models --llama-server-binary /absolute/path/to/llama-server
curl -s http://127.0.0.1:11434/api/chat \
  -d '{"model":"my-model","messages":[{"role":"user","content":"hi"}]}'

# Run the Plasm WASM reference node
cargo run -p plasm --bin plasmd -- start
cargo run -p plasm --bin plasmd -- run examples/hello.wasm

# Build and preview the GitHub Pages documentation site locally (requires pandoc)
python3 scripts/build_site.py
python3 -m http.server -d _site 8090
```

---

## Documentation index

- **GitHub Pages Site:** [msitarzewski.github.io/phase](https://msitarzewski.github.io/phase/) (`site/pages/*.html`, `site/help/*.md`)
- **Guides:** [Install & Updates](site/help/install.md) · [First Chat & Circles](site/help/first-chat.md) · [Open WebUI, Pi & OpenCode](site/help/apps-and-agents.md) · [Models & Sharing](site/help/models-and-sharing.md) · [Operator Policy](site/help/operator-policy.md) · [Workers & Backends](site/help/workers-and-backends.md) · [Tier-1 GPU Pooling](site/help/trusted-circle-sharding.md) · [Cloud Relay & Roaming](site/help/cloud-relay-and-privacy.md)
- **Technical Reference:** [HTTP API](site/help/http-api.md) · [CLI & Env Vars](site/help/cli-and-env.md) · [Phase Protocols & DHT](site/help/protocols.md) · [Cryptography & Receipts](site/help/cryptography-and-receipts.md) · [Architecture & Crates](site/help/architecture-and-crates.md)
- **Project Records:** [MISSION.md](memory-bank/MISSION.md) · [LUCID v0.2 Tracker](memory-bank/releases/lucid-v0.2/README.md) · [crates/lucidd/README.md](crates/lucidd/README.md) · [crates/plasm/README.md](crates/plasm/README.md) · [decisions.md](memory-bank/decisions.md)

---

## License

- **Phase substrate & Plasm** (`phase-identity`, `phase-net`, `phase-manifest`, `phase-receipt`, `phase-protocol`, `phase-artifact-server`, `plasm`): **Apache-2.0**
- **LUCID daemon & Desktop app** (`lucidd`, `apps/lucid-desktop`): **AGPL-3.0-or-later**

See per-crate `Cargo.toml` manifests and the top-level [LICENSE](LICENSE) file.
