# LUCID Desktop (Tauri v2)

Cross-platform desktop application for LUCID targeting **macOS Apple Silicon** (`.dmg` / `.app`), **Ubuntu Linux x86_64 & ARM64** (`.deb` / `.AppImage`), and **Windows x86_64** (per-user NSIS `-setup.exe`).

## What's built in

- **Streaming Multimodal Chat, Context Management & Capability Mesh (`v0.3.0`):** Built-in Chat with configurable `1K–16K` local reply limits (`8192` remote cap), live SVG Context Gauge (`75%`/`90%`), non-destructive `/compact`, Multimodal Vision, **magic-byte-validated WAV audio & PDF attachments** (`25 MiB` per file / `64 MiB` thread budget, strict Public Pool privacy lock), inline verified **`CapabilityArtifactCard`** previews (images, WAV audio, video, sandboxed SVG, 3D `.glb`, transcripts/OCR), live **`Mesh · N capabilities`** header pill & popover, Stop, Copy, **Local Only** toggle, fair Prompt Queue, and honest Route vs. Verification badges.
- **One-Click Verified Models & Phase B4 Public Pool Isolation:** Download SHA-256-verified Starter Text/Vision GGUF packs and LUMEN image models (`SD 1.5`, `FLUX.3 Klein`, `Qwen-Image 2.1 Turbo`) inside the unified **Models (`Text | Images`)** modal. Opt-in Public Pool chats (`public_consume_enabled`, default-OFF) automatically run on `lucidd`'s Phase B4 isolated outbound-only ephemeral `libp2p` transport (`Ephemeral transport active · PeerId isolated`).
- **Floating Activity Monitor (`Metrics | Flow`):** Click **Monitor** in the top bar for live throughput, queue depth, resident models, slice wire-dedup stats, and an animated **Flow** topology map (`Local Client → LUCID Coordinator → This Device + Helpers`) with strictly metadata-only privacy (zero prompts, replies, PeerIds, or IPs).
- **Context Window Selector (`8K`–`256K`):** Choose `8K (Default)`, `16K`, `32K (Coding)`, `64K`, `128K (High VRAM)`, or `256K (Max VRAM)` in **Settings & Safety (⚙)** with automatic sidecar restart and VRAM headroom warnings.
- **Cluster GPU Helper Picker & Virtual Cluster Sharing:** Open **Cluster** to manage Discrete Slice Quorum across enrolled helpers, trigger live **Rebalance**, or optionally share a warm pooled cluster model via `public_donate_cluster_models`.
- **Verified Software Updates:** Top-bar **Update** pill and **Settings & Safety → Software Updates** verify SHA-256 plus OS signatures (Apple Developer ID + Gatekeeper on macOS; Authenticode + RFC 3161 + build-time publisher pinning on Windows; `.deb` download on Linux).

## Windows installation and updates

Download `LUCID-<version>-x86_64-pc-windows-msvc-setup.exe` from [GitHub Releases](https://github.com/msitarzewski/phase/releases) or use [`install-lucid.ps1 -Desktop`](../../site/help/install.md#windows-x86_64) (works on Windows PowerShell 5.1 / Windows 11 Home and PowerShell 7; add `-Silent` for unattended setup). Setup runs per user without elevation and registers `lucid://` and `.lucidinvite`. The Desktop app launches its bundled `lucidd.exe` without a console window.

In **Settings & Safety → Software Updates**, choose **Check Now**. A signed release build checks SHA-256, Windows Authenticode, the Code Signing EKU and an RFC 3161 timestamp before launching the installer. The publisher must match both the running executable and the subject embedded by release CI from the Azure-signed sidecar. Complete setup and reopen LUCID. An unsigned development build cannot launch updates. Use `-Desktop -FromDir <folder> -AllowUnsigned` on an explicitly chosen local test build.

## LUMEN image workspace (shipping opt-in in `v0.3.0`)

Desktop is a thin client of `lucidd`: authenticated loopback
`/api/lucid/images` controls configure models and runtime, and
`/api/lucid/images/generate` streams verified result/progress events.
Desktop does not spawn a model runtime, own a model catalog, select peers
or allocate GPU memory. The independent `lumend` CLI remains a research
and diagnostic tool; its Rust worker is reused inside the daemon.

1. Build `lucidd`, stage the daemon sidecar and build the app normally.
   For exact distributed placement, build the pinned runtime and helper
   using the [LUMEN runtime instructions](../../crates/lumend/README.md).
2. Select **Image** in Chat (or **Create image** when there is no text model).
   Choose the trusted `sd-cli` runtime and import the desired model
   components. Model files stay read-only and are content-pinned by the
   engine.
3. Choose **Auto**, **Local only**, or **Trusted Circle · distributed**,
   the model, resolution and optional seed, then submit `/image <prompt>`.
   Auto requires a verified distributed placement when Cluster mode is
   enabled; it never silently falls back to local. Distributed placement
   currently supports Qwen Image 2.1 Turbo only. FLUX.3 Klein and SD 1.5
   remain explicitly local until their distributed graphs are qualified.
4. To offer a helper GPU, enable Cluster mode, enroll the coordinator,
   import the matching LUMEN RPC helper runtime, select its device, and
   explicitly enable **Share image capacity**. This is independent of text
   inference sharing. On the coordinator, select the enrolled helper in
   the existing Trusted Circle cluster configuration.
5. Set safe local/helper VRAM budgets; the daemon acquires exclusive
   workload reservations before inference, releases idle resident text
   workers, and does not accept new text work while an image lease is
   active. A helper revocation or incomplete exact plan refuses the result.
6. Stop cancels by closing the engine's response stream. The image is
   displayed only after signed receipt/PNG verification. Save PNG is an
   explicit OS save dialog; FLUX local reference edits use an exact PNG
   CID in the signed job. A chat model may request `generate_image` only
   after user opt-in and per-call approval; it gets metadata, not image bytes.

The current prototype is not a production distributed release. It is
disabled in Tor mode, uses a private transient per-job directory, and does
not persist images in chat history. Helpers need the matching patched RPC
runtime with an independent lease buffer budget. No automatic runtime
downloads/provisioning, cross-host qualification, distributed FLUX edits,
model-fragment residency or signed runtime bundle distribution is claimed.
The normal user profile and installed LUCID app are not modified by the
isolated lab.

## Security & Sandbox Architecture

- **Zero root**: refuses to run as `uid == 0`.
- **Token isolation**: the WebView never receives the `lucidd` local control bearer token; all authenticated `/api/lucid/*` calls happen strictly inside the Rust backend over `127.0.0.1` (`no_proxy()`, redirects disabled).
- **Permission-first onboarding**: on first run, `lucidd` executes a strictly read-only hardware and local-model probe (Ollama / LM Studio / local `.gguf` folders) and asks explicit permission before sharing any model or installing the SHA-256-pinned `llama-server` runtime.
- **Minimal Tauri v2 capabilities**: `capabilities/default.json` allows only window controls, OS folder selection, and local chat-app URL opening (validated in Rust), while `capabilities/monitor.json` gives the floating Activity Monitor zero dialog/opener/filesystem permissions. No JS shell execution or arbitrary filesystem access.
- **Strict CSP**: blocks external scripts, remote fetches, and framing.

## Local Development & Packaging

```bash
# 1. Build lucidd (release) and stage it as the Tauri sidecar
cargo build -p lucidd --release --locked
bash apps/lucid-desktop/stage-sidecar.sh target/release/lucidd

# 2. Install frontend dependencies & check types
cd apps/lucid-desktop
npm install
npm run check

# 3. Run in development or build native installers
npm run tauri dev
npm run tauri build
```

On Windows x86_64, run from the repository root in Git Bash with Node.js 22 and the MSVC toolchain installed.

```bash
cargo build -p lucidd --release --locked --target x86_64-pc-windows-msvc
bash apps/lucid-desktop/stage-sidecar.sh target/x86_64-pc-windows-msvc/release/lucidd.exe x86_64-pc-windows-msvc
cd apps/lucid-desktop
npm ci
npm run check
npx tauri build --target x86_64-pc-windows-msvc --bundles nsis
```

Local builds are unsigned by default. Release CI signs the daemon before staging it and supplies the Windows signing command during Tauri packaging.
