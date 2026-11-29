# LUCID Desktop (Tauri v2)

Cross-platform desktop application for LUCID targeting **macOS Apple Silicon** (`.dmg` / `.app`), **Ubuntu Linux x86_64 & ARM64** (`.deb` / `.AppImage`), and **Windows x86_64** (per-user NSIS `-setup.exe`).

## What's built in

- **Streaming Chat & Prompt Queue:** Built-in memory-only chat (up to `4096` output tokens, Stop, Copy, **Local Only** toggle, verified trust badges) showing `"Waiting for an open slot (position N of M)"` when sharing a GPU fairly across friends or coding agents.
- **Floating Activity Monitor (`Metrics | Flow`):** Click **Monitor** in the top bar for live throughput, queue depth, resident models, and an animated **Flow** topology map (`Local Client → LUCID Coordinator → This Device + Helpers`) with strictly metadata-only privacy (zero prompts, replies, PeerIds, or IPs).
- **Context Window Selector (`8K`–`256K`):** Choose `8K (Default)`, `16K`, `32K (Coding)`, `64K`, `128K (High VRAM)`, or `256K (Max VRAM)` in **Settings & Safety (⚙)** with automatic sidecar restart and VRAM headroom warnings.
- **Cluster GPU Helper Picker:** Open **Cluster** to pick enrolled helpers, set RPC-first split weights, and click **Save Helpers & Restart Service**.
- **Verified Software Updates:** Top-bar **Update** pill and **Settings & Safety → Software Updates** verify SHA-256 plus OS signatures (Apple Developer ID + Gatekeeper on macOS; Authenticode + RFC 3161 + build-time publisher pinning on Windows; `.deb` download on Linux).

## Windows installation and updates

Download `LUCID-<version>-x86_64-pc-windows-msvc-setup.exe` from [GitHub Releases](https://github.com/msitarzewski/phase/releases) or use [`install-lucid.ps1 -Desktop`](../../site/help/install.md#windows-x86_64) (works on Windows PowerShell 5.1 / Windows 11 Home and PowerShell 7; add `-Silent` for unattended setup). Setup runs per user without elevation and registers `lucid://` and `.lucidinvite`. The Desktop app launches its bundled `lucidd.exe` without a console window.

In **Settings & Safety → Software Updates**, choose **Check Now**. A signed release build checks SHA-256, Windows Authenticode, the Code Signing EKU and an RFC 3161 timestamp before launching the installer. The publisher must match both the running executable and the subject embedded by release CI from the Azure-signed sidecar. Complete setup and reopen LUCID. An unsigned development build cannot launch updates. Use `-Desktop -FromDir <folder> -AllowUnsigned` on an explicitly chosen local test build.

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
