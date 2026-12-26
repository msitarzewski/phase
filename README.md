# Phase

**Open, verifiable peer-to-peer compute across macOS, Windows, and Linux — driving LUCID (AI inference), LUMEN (decentralized image generation & editing), and PLASM (globally distributed WebAssembly compute).**

Phase is a workload-neutral, Apache-2.0 peer-to-peer substrate (`libp2p 0.57`, persistent Ed25519 identities, signed job manifests, streaming execution receipts, and content-addressed blob transfer) built with `#![deny(unsafe_code)]`, zero accounts, zero billing, and zero vendor lock-in.

- **Website & Docs:** [phasebased.net](https://phasebased.net/) · **[Try Web Chat (US)](https://chat.phasebased.net/)** · **[EU Mirror](https://eu.chat.phasebased.net/)** · **[Get LUCID `v0.3.10` (Releases)](https://github.com/msitarzewski/phase/releases/tag/v0.3.10)** · **[Security Policy](SECURITY.md)** · **[60-Second Quickstart](docs/friends-and-family-quickstart.md)**
- **AI Crawler & Agent Discovery:** [`llms.txt`](https://phasebased.net/llms.txt) · [`llms-full.txt`](https://phasebased.net/llms-full.txt) · **[HTTP API](site/help/http-api.md)** · **[Network Protocols](site/help/protocols.md)** · **[Receipt Spec](docs/RECEIPT-SPEC.md)** · **[Run a Relay or Web Gateway](docs/community-infrastructure.md)**

---

## Start with LUCID in 60 seconds

Every GitHub Release ships a unified `SHA256SUMS.txt` verified fail-closed before unpacking, with signed OS installers and verified in-app (**Settings -> Software Updates**) and CLI (`lucidd update`) updates. Latest stable release: **`v0.3.10`** — zero accounts, zero billing, zero lock-in.

- **macOS (Apple Silicon + Intel Consumer-First, Desktop `.dmg` + CLI):** Download the Apple Developer ID notarized & stapled `LUCID_0.3.10_aarch64.dmg` (M1–M5) or `LUCID_0.3.10_x64.dmg` (Intel Consumer-First) from [Releases](https://github.com/msitarzewski/phase/releases), or run (auto-detects architecture):
  ```bash
  curl -fsSL https://raw.githubusercontent.com/msitarzewski/phase/main/scripts/install-lucid.sh | bash -s -- --app
  ```
- **Windows `x86_64` (Desktop `.exe` + CLI):** Download the Azure Artifact Signed (Authenticode) per-user `LUCID-<version>-x86_64-pc-windows-msvc-setup.exe` from [Releases](https://github.com/msitarzewski/phase/releases) (zero UAC prompt; registers `lucid://` & `.lucidinvite`). Or install via PowerShell (compatible with Windows PowerShell 5.1 and PowerShell 7; add `-Silent` for unattended setup, or omit `-Desktop` for standalone `lucidd.exe`):
  ```powershell
  Invoke-WebRequest -UseBasicParsing -Uri https://raw.githubusercontent.com/msitarzewski/phase/main/scripts/install-lucid.ps1 -OutFile .\install-lucid.ps1
  powershell -NoProfile -ExecutionPolicy Bypass -File .\install-lucid.ps1 -Desktop
  ```
- **Linux (`x86_64` & `aarch64`, Desktop `.deb` + CLI):** Install the `.deb` from [Releases](https://github.com/msitarzewski/phase/releases), or install the baseline `x86-64` tarball CLI (zero AVX2/BMI2 requirements):
  ```bash
  curl -fsSL https://raw.githubusercontent.com/msitarzewski/phase/main/scripts/install-lucid.sh | bash
  ```

See [site/help/install.md](site/help/install.md) for checksum verification, offline installs, and verified auto-updates.

---

## The three flagships

### LUCID — Private AI inference, Capability Mesh & GPU pooling (Shipping in `v0.3.10` · AGPL-3.0-or-later)

Personal, private, powerful AI on your own machines and across friends or teams you explicitly invite — running locally or pooled across heterogeneous GPUs without accounts or cloud middlemen.

- **Trusted-Circle GPU pooling & Pinned Keep-Warm:** Automatic Discrete Slice Quorum over Noise-encrypted `/phase/capacity-offer/1.0.0`, trusted-source slice hydration (`/phase/shard-hydrate/1.0.0`), wire-deduplicated `/phase/shard-rpc/2.0.0`, and slice-planned RPC pre-eviction powered by SHA-256-pinned `llama.cpp b13526` (Mistral 5 Nano + non-breaking `b12977` legacy compatibility across Metal, CUDA, ROCm, Vulkan, CPU) plus Apple Silicon `MLX` and native Windows Job Object RPC supervision. Supports `pinned_cluster_models` (**Keep Warm**, cap 8) with non-preempting idle admission, automatic 10-minute idle unload for unpinned models, and macOS AC-power sleep protection (`AcSleepGuard`).
- **Chat-first workspace, Context Management, Multimodal Vision, Discover for Me & Activity Monitor:** Full-window Chat with Chat Folders, 283 Agency Agents `$typeahead`, opt-in **Discover for me** read-only local engine & GGUF model discovery (LM Studio, Ollama, HuggingFace Hub, `llama.cpp`, Jan, GPT4All, Downloads), zero-copy APFS/reflink model imports, live calibrated Context Gauge (`75%`/`90%`), non-destructive `/compact` summarization, configurable `1K–16K` local reply limits with `Continue` (`8192` strict remote peer cap), automatic `mmproj` discovery, Vision badges, screenshot drag-and-drop/`Cmd+V`, offline Markdown/KaTeX/Mermaid/HTML rendering, collapsible `<think>` traces, fair FIFO Prompt Queue, `8K-256K` context + `q8_0` KV cache, and a compact Pin-able **Activity Monitor** (`Flow | Metrics`) with round-trip time charting and metadata-only telemetry.
- **Full MCP `2026-07-28`, Browser Auto-Launcher & Managed Node.js LTS:** Visual Stdio + Streamable HTTP MCP host with **OAuth 2.1** (PKCE `S256`, PRM, CIMD/DCR), **Resources & Prompts**, interactive **MRTR Elicitation**, receipt-verified Tool Approval Cards, cross-platform Chromium/Edge/Brave Web Browser CDP auto-launcher, built-in Tor `.onion` DuckDuckGo search & local folder tools, and an optional compile-time SHA-256-verified portable **Node.js `v24.23.0` LTS** runtime ([docs/managed-runtimes.md](docs/managed-runtimes.md)).
- **Drop-in Ollama & OpenAI `/v1` APIs:** Speaks both `/api/*` and `/v1/chat/completions` (streaming, vision, native tool calling) on loopback (`127.0.0.1:11435` Desktop / `127.0.0.1:11434` CLI) for Open WebUI, Pi, OpenCode, and Hermes — verifying signed Ed25519 receipts on every remote reply.
- **Default-deny circles, verified Phase Boot USB creator & native Tor/TailsOS mode:** Serving is off by default (`providing_enabled = false`); hot-reloadable `policy.toml` enforces battery, thermal, schedule, and concurrency limits; native zero-`unsafe` `--tor-socks5` and v3 `.onion` routing support TailsOS join-only workflows; and **File → Create Boot Image…** downloads and flashes Ed25519-verified **Phase Boot** USB images directly from live US/EU mirrors (`https://boot.phasebased.net` & `https://eu.boot.phasebased.net`).
- Also surfaces **LUMEN** image generation right inside LUCID Desktop's clean interface.

### LUMEN — Decentralized image generation & editing (Shipping in `v0.3.0` · Opt-in)

Decentralized, verifiable diffusion and image editing built on the Phase substrate (`crates/lumend`, integrated into `lucidd` with compile-time SHA-256-pinned managed `sd-cli` runtime distribution and one-click verified downloads in LUCID Desktop's unified **Models (Text | Images)** modal; default `share_images = false`, Tor & Windows ACL fail-closed).

- **Open diffusion pipelines & pinned runtimes:** Targets `SD 1.5`, `FLUX.3 Klein`, and `Qwen-Image 2.1 Turbo` with local execution (consent-gated compile-time SHA-256-pinned `sd-cli` across 3 distributions / 70 verified member digests in `managed-runtimes.json`) and distributed leased GPU diffusion (`/phase/shard-rpc/leased/1.0.0`, `SlotQueue::try_acquire_exclusive`) over Phase's content-addressed artifact plane and Ed25519 `verify_strict` receipt verification.
- **Unified user experience:** Surfaced cleanly inside LUCID Desktop alongside chat and multimodal vision, reusing the same default-deny circles, operator thermal/battery guardrails, and verified update pipeline. Consuming capacity never requires contributing capacity.

### PLASM — Globally distributed WebAssembly compute (Reference Wasm Node · Apache-2.0)

Sandboxed, verifiable WebAssembly execution built as an equal-citizen Phase node (`crates/plasm`, `#![deny(unsafe_code)]`) alongside LUCID, plus default-deny Trusted Circle WASM sharing (`share_wasm = false` by default, `plasmd circle` CLI, independent CPU pool, pre-approved local CID allowlist, live revocation, and Tor/Windows fail-closed guards; merged at `79af763` and **verified 7/7 live across two physical Macs** via `scripts/plasm-circle-two-host.sh`).

- **Sandboxed Wasmtime runtime:** `plasmd` (`compute`, `circle`, `serve`) + `WasmtimeWorker` (Wasmtime 36 LTS `36.0.25` with shared engine/module cache, default-deny admission, and `StoreLimits`) implements `phase-protocol::Worker` for `JobSpec::Wasm` workloads, paired with `phase-discover`, `phase-verify`, and `phase-fetch` powering the live **Phase Boot** US/EU signed HTTPS mirrors (`https://boot.phasebased.net` & `https://eu.boot.phasebased.net` with offline Ed25519 root → delegated key chain and 2-of-2 signed `/v1/time`).
- **Verifiable spare-cycle compute for everyone:** Emits signed Ed25519 `verify_strict` execution receipts (`SignedReceipt` + `CommitmentAccumulator`), empowering researchers, students, and independent builders with consumer-grade computers to run deterministic simulations and compute jobs across trusted circles (public/anonymous WASM execution remains fail-closed).

---

## Cross-platform from day one

| Platform | Installer & Signing | LUCID (AI Inference — Shipping) | LUMEN (Images — Preview) | PLASM (Wasm Compute — Apache-2.0) |
|---|---|---|---|---|
| **macOS (Apple Silicon `aarch64`)** | Apple Developer ID notarized & stapled `.dmg` + CLI (`install-lucid.sh`) | Metal (`llama.cpp b13526` / legacy `b12977`) & native `MLX` | Apple Silicon local & leased GPU diffusion | `plasmd` (Wasmtime 36 LTS) |
| **macOS (Intel `x86_64`)** | Apple Developer ID notarized & stapled `_x64.dmg` + CLI (`install-lucid.sh`) | Consumer-First (Chat, Trusted Circle, Public Pool) | Remote Circle diffusion | `plasmd` (Wasmtime 36 LTS) |
| **Windows (`x86_64`)** | Per-user Azure Artifact Signed `.exe` (zero UAC) + PowerShell CLI (`install-lucid.ps1`) | NVIDIA CUDA & AMD Radeon / Intel Arc Vulkan | CUDA & Vulkan local / leased GPU diffusion | `plasmd` (Wasmtime 36 LTS) |
| **Linux (`x86_64` & `aarch64`)** | Desktop `.deb` + baseline `x86-64` tarball (`install-lucid.sh`) + Cloud Relay script | NVIDIA CUDA, AMD ROCm, Vulkan, CPU (zero AVX2/BMI2 baseline) | CUDA / Vulkan / ROCm local & leased GPU diffusion | `plasmd` (Wasmtime 36 LTS) |

---

## Measured on physical hardware

![Live 81 GB DeepSeek-V4-Flash chat and Activity Monitor topology flowchart across 3 heterogeneous GPUs (Apple Silicon Metal 34L + Linux NVIDIA CUDA 3L + Apple Silicon Metal 6L) over zero-SSH Noise-encrypted shard-RPC](site/static/deepseek-3gpu-live.jpg)

*Live 81 GB `deepseek-v4-flash:0731` running across 3 heterogeneous cross-OS, cross-vendor GPUs (`Local Metal 34L` + `Helper 1 CUDA 3L` + `Helper 2 Metal 6L` = `27/27` slices, `121.5 GiB` live pool) in LUCID Desktop Chat + Activity Monitor over zero-SSH Noise-encrypted shard-RPC.*

- **81 GB 3-GPU cross-OS/cross-vendor sharding (Run #16):** `deepseek-v4-flash:0731` across Mac M5 Max Metal (`34/43L`) + Ubuntu Desktop NVIDIA RTX 5060 Ti CUDA 12.8 (`3/43L`) + Mac M1 Max Metal (`6/43L`) hit **`94.5 MiB/s` (~755 Mbps)** wired CUDA weight streaming, **`2.31-2.33 s` warm TTFT**, and **`8.2-8.6 tok/s`** verified decode (`67 tokens` in `10.55 s`), with live Open WebUI streaming, two live-verified `600 s` automatic idle unloads, and live `AcSleepGuard` verification.
- **Remote Ed25519 receipt verification:** **`126/126` (`100%`)** remote peer-verified Ed25519 receipts across live WAN, Cloud Relay, and LAN qualification runs.
- **NVIDIA RTX 5060 Ti 16 GB (CUDA 12.8):** **`50.9 tok/s`** at concurrency `c=2`, **`30.0 tok/s`** at `160 ms` TTFT (`c=1`).
- **3-GPU sliced `gemma-4-12B`:** **`37.5 tok/s`** at `c=4` across Metal + CUDA + Metal.
- **Apple Silicon MLX over Cellular + VPN + Cloud Relay:** **`71.3 tok/s`** (`124 ms` TTFT) remotely, and **`98.0 tok/s`** combined 2-Mac simultaneous burst.
- **Resumable P2P content plane:** **`10.18 GB`** `/phase/blob/1.0.0` transfer with mid-stream interrupt and exact-offset resume + whole-file SHA-256 verification.
- **Isolation & baseline portability:** Empirical cross-tenant KV-cache isolation (`--no-cache-prompt --cache-ram 0 --cache-reuse 0`) and zero-`SIGILL` execution of baseline `x86-64` builds on a 2012 Ivy Bridge laptop.
- **Two-Mac physical LUMEN & Trusted Circle PLASM qualification (`7e3547a`, `79af763`):** Physical two-Mac `Qwen-Image 2.1 Turbo` (`1024x1024`, `31+1` blocks, **`255.445 s`**), default-deny refusal, mid-job revocation without publishing, re-enable recovery (`256x256` in `52.781 s`); **7/7 live two-Mac Trusted Circle PLASM verification** (`scripts/plasm-circle-two-host.sh`: default-deny, opt-in `verify_strict` receipt + SHA-256 commitment parity, unapproved CID refusal, 0s mid-run revocation, re-enable recovery, requester cancel, per-peer revoke); **`1,137`** passing Rust tests + **`38`** frontend unit tests (`0` failed).
- **Dual-signed distribution:** Apple Developer ID notarized & stapled macOS builds and Azure Artifact Signed Windows Desktop & CLI releases via zero-secret GitHub OIDC.

See the [authoritative v0.2 tracker](memory-bank/releases/lucid-v0.2/README.md) and [physical fleet progress report](memory-bank/releases/lucid-v0.2/fleet-progress-report.md).

---

## Security boundaries, adversarial review, and honest limits

See **[SECURITY.md](SECURITY.md)** for the full threat model, multi-round cross-model adversarial review record (3 independent frontier model families + **1,160+ automated tests**, framed honestly as automated review that complements—never replaces—human audits), self-verification commands, and **Private Vulnerability Reporting** ([report privately](https://github.com/msitarzewski/phase/security/advisories/new) — no cash bug bounty; open source with credit and PRs warmly welcomed).

- **What signed receipts prove (and do not prove):** Ed25519 `SignedReceipt` envelopes and replayed `CommitmentAccumulator` chains prove **attributable transcript integrity** — that a specific `PeerId` signed the exact streamed bytes for a `SignedManifest`. They do **not** prove absence of hidden weight quantization, model substitution, or hardware enclave isolation. Wire format, verification steps, and test vector: [docs/RECEIPT-SPEC.md](docs/RECEIPT-SPEC.md).
- **Prompt visibility:** Serving peers process plaintext prompts. For sensitive prompts that must never leave your machine, keep serving local (`X-Lucid-Local-Only: true` or local-only mode).
- **GPU pooling trust model:** Tier-1 Trusted-Circle GPU pooling carries **SSH-equivalent trust** among explicitly invited peers. Tier-2 `UntrustedSpotChecked` sharding remains **fail-closed**.
- **Open Public Pool, Phase B4 Ephemeral Desktop Transport & Dual-Region Web Gateways (`v0.3.0`, default-OFF):** Both `public_consume_enabled` and `public_donate_enabled` default strictly to `false`, enforce `Local > Trusted Circle > Public Pool` GPU preemption, reject tools/images/sharding/WASM on public text routes, guard private Desktop chats with `X-Lucid-No-Public-Fallback: true`, and lock WAV/PDF attachment threads strictly private. In `v0.3.0`, **Phase B4** isolates persistent Desktop Public Pool consumption onto a dedicated outbound-only in-memory `libp2p` swarm (`NodeIdentity::generate()`, 30-min idle + rate-limited manual rotation, zero persistent `PeerId` leakage).
- **Managed runtime isolation:** Optional portable Node.js `v24.23.0` LTS, `llama.cpp b13526` (plus recognized legacy `b12977`), LUMEN `sd-cli`, and curated Starter Text/Vision/Image downloads are pinned by compile-time SHA-256 over strict HTTPS origin allowlists with held advisory `.tmp` locks through atomic rename, and remain disabled in Tor/TailsOS mode. See [docs/managed-runtimes.md](docs/managed-runtimes.md).
- **Active post-`v0.3.10` roadmap tracks:** Cross-gateway load heartbeats, hostile-testnet soak & abuse qualification, independent correctness-evidence validator seam, native Windows & Linux LUMEN ACL qualification, Phase Boot Secure Boot UKI signing & ARM64 bare-metal qualification, and Linux ARM64 VM qualification.

---

## Repository structure

```text
phase/
├── Cargo.toml                     # Workspace root (edition 2021, rust-version 1.89)
├── apps/
│   └── lucid-desktop/             # Cross-platform Tauri v2 + Svelte 5 app (macOS .dmg, Windows .exe, Linux .deb)
├── crates/
│   ├── phase-identity/            # Persistent Ed25519 identity (0600)          Apache-2.0
│   ├── phase-net/                 # libp2p 0.57, Kademlia, Relay v2, /phase/*   Apache-2.0
│   ├── phase-manifest/            # Generic SignedManifest<T> (verify_strict)   Apache-2.0
│   ├── phase-receipt/             # Generic SignedReceipt<T> (verify_strict)    Apache-2.0
│   ├── phase-protocol/            # Worker trait, JobSpec, CommitmentAccumulator Apache-2.0
│   ├── phase-artifact-server/     # Content-addressed HTTP Range server         Apache-2.0
│   ├── plasm/                     # Reference Wasm node (plasmd) + Phase Boot   Apache-2.0
│   ├── lumend/                    # LUMEN diffusion worker & standalone CLI     Qualification
│   └── lucidd/                    # Managed engine: LUCID + LUMEN + local WASM  AGPL-3.0-or-later
├── boot/                          # Phase Boot portable RAM-only OS (live US/EU mirrors, USB creator, sign-release.py)
├── site/                          # GitHub Pages site, releases & searchable docs (rendered + raw .md)
├── scripts/
│   ├── build_site.py              # Builds & verifies _site/, raw .md mirrors, llms.txt & llms-full.txt
│   ├── check-managed-runtimes.py  # Audits & updates compile-time SHA-256 Node.js LTS pins
│   ├── install-lucid.sh           # Verified macOS & Linux installer
│   ├── install-lucid.ps1          # Verified Windows x86_64 installer
│   ├── setup-cloud-relay.sh       # One-command unprivileged Linux Cloud Relay (+ opt-in web gateway & boot mirror) setup
│   ├── bench-gateway.py           # Zero-dependency Web Chat Gateway benchmark (p50/p95/p99, Auto model mix)
│   ├── sign-macos-release.sh      # Local Mac Keychain Developer ID + notarization + staple
│   ├── sign-windows-binary.ps1    # Shared CI + local Azure Artifact Signing script
│   └── phase-validate.sh          # Fingerprinted build/test/security/release validation harness
├── docs/
│   ├── RECEIPT-SPEC.md            # SignedReceipt v1 wire format, verification steps & Proven/Not Proven matrix
│   ├── community-infrastructure.md # Operator guide: Community Relay + mirrored Public Web Gateway
│   ├── friends-and-family-quickstart.md
│   ├── managed-runtimes.md        # Managed Node.js LTS security boundaries & SLA runbook
│   ├── tails-and-tor-guide.md
│   ├── building-on-ubuntu.md
│   └── cross-architecture-demo.md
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

# Run the PLASM WebAssembly reference node
cargo run -p plasm --bin plasmd -- start
cargo run -p plasm --bin plasmd -- run examples/hello.wasm

# Build and preview the documentation site (includes raw .md mirrors, llms.txt & llms-full.txt)
python3 scripts/build_site.py
python3 -m http.server -d _site 8090
```

---

## Documentation, AI discovery, and license

- **Website:** [phasebased.net](https://phasebased.net/)
- **Machine-Readable Indexes:** [`llms.txt`](https://phasebased.net/llms.txt) · [`llms-full.txt`](https://phasebased.net/llms-full.txt) · Raw Markdown mirrors at `https://phasebased.net/help/<slug>.md`
- **Guides & Specs:** [Install & Updates](site/help/install.md) · [First Chat & Circles](site/help/first-chat.md) · [Apps, Agents & MCP](site/help/apps-and-agents.md) · [Models & Sharing](site/help/models-and-sharing.md) · [Operator Policy](site/help/operator-policy.md) · [Workers & Backends](site/help/workers-and-backends.md) · [Tier-1 GPU Pooling](site/help/trusted-circle-sharding.md) · [Cloud Relay & Tor](site/help/cloud-relay-and-privacy.md) · [LUMEN Image Generation](site/help/lumen.md) · [PLASM WebAssembly Compute](site/help/plasm.md) · [HTTP API](site/help/http-api.md) · [CLI & Env Vars](site/help/cli-and-env.md) · [Phase Protocols](site/help/protocols.md) · [Cryptography & Receipts](site/help/cryptography-and-receipts.md) · [Architecture & Crates](site/help/architecture-and-crates.md) · [Managed Runtimes Runbook](docs/managed-runtimes.md)
- **Project Records:** [MISSION.md](memory-bank/MISSION.md) · [LUCID v0.2 Tracker](memory-bank/releases/lucid-v0.2/README.md) · [crates/lucidd/README.md](crates/lucidd/README.md) · [crates/plasm/README.md](crates/plasm/README.md) · [decisions.md](memory-bank/decisions.md)

### License

- **Phase substrate & PLASM** (`phase-identity`, `phase-net`, `phase-manifest`, `phase-receipt`, `phase-protocol`, `phase-artifact-server`, `plasm`): **Apache-2.0**
- **LUCID daemon & Desktop app** (`lucidd`, `apps/lucid-desktop`): **AGPL-3.0-or-later**

See per-crate `Cargo.toml` manifests and the top-level [LICENSE](LICENSE) file.
