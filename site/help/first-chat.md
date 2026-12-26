# Your first chat and joining a circle

LUCID starts in **consume-only** mode by default: it never shares your GPU or uploads model files unless you explicitly turn sharing on. You can chat privately on your own models, join a friend's private circle with a one-time link, watch live routing in Activity Monitor, or plug in Open WebUI, Pi, OpenCode, and Hermes Agent.

> [!NOTE]
> Everything on this page—including pinned `llama.cpp b12977`, one-click SHA-256-verified Starter Text/Vision & LUMEN downloads, **Capability Mesh** (magic-byte-validated WAV audio & PDF attachments, inline verified artifact cards, live **Mesh Capabilities** popover, and bridged local studios), **Phase B4 isolated ephemeral Public Pool transport**, Chat Context Management, the **MCP `2026-07-28`** dual-era engine, the **Web Browser auto-launcher** (Chrome, Edge, Brave, Vivaldi, Chromium), 1-click **managed portable Node.js `v24.23.0` LTS**, compact resizable **Activity Monitor** with Pin toggle, Multimodal Vision, offline Markdown/KaTeX/Mermaid/HTML rendering, opt-in local chat history, slice hydration / wire-dedup telemetry, dual-region **Web Chat Gateways** (`chat.phasebased.net` & `eu.chat.phasebased.net`), and **Route / Verification** badges—ships in **`v0.3.0`**. See [Download & Release Notes](../releases.html#release-notes) to install or upgrade.

## Using the built-in Desktop Chat

1. Open **LUCID** and complete the brief welcome screen (click **Start Privately (Don't Share)** to stay consume-only).
2. On Client Mode devices (under 6 GB VRAM) and Tor / TailsOS sessions, LUCID opens straight into the clean **Chat-first Consumer UI** (Simple Mode) with zero provider screens. On provider devices, pick any **On Device** or **Circle** model and click **Chat**.
3. Type a message (or start with a slash command like `/compact`, `/diagram`, `/research`, or `/concise`) and press Enter or **Send**. Replies stream live token by token (default `4096` output tokens, configurable from `1K` to `16K` locally when Context Window is `32K+`, with an automatic **Continue** prompt whenever a reply reaches the length limit).

What the chat panel includes:

- **Unified full-window workspace & Chat Folders:** Both Providing / Power Mode (**Chat | Models** switcher) and Client Mode share the exact same full-window two-pane Chat interface—Chats &amp; Folders on the left, centered editorial Chat + Vision dropzone on the right. Create folders, pin threads, or drag any chat onto a folder to organize your saved history (hard-locked RAM-only in Tor / TailsOS mode).
- **Multimodal Vision & Capability Mesh (WAV audio, PDF & inline artifact cards):** Models paired with a verified `mmproj` projector automatically display a **Vision** badge for drag-and-drop or clipboard screenshots (`Cmd+V` / `Ctrl+V`). In **`v0.3.0`**, you can also attach **WAV audio (`.wav`)** and **PDF (`.pdf`)** files (magic-byte verified, `25 MiB` per file / `64 MiB` thread budget, strictly private—attachment threads never cross to the Public Pool) to invoke local, bridged studio, or Trusted Circle capabilities (`audio.transcribe`, `document.ocr`, `image.generate`, `audio.speak`, `mesh3d.generate`, `video.generate`) with inline verified artifact cards and a compact **`Mesh · N capabilities`** header popover.
- **Offline-first rich rendering:** Assistant replies render GFM **Markdown** (tables, headings, lists, links), offline **KaTeX LaTeX math** (`$$...$$`, `$...$`, `\[...\]`, `\(...\)`), syntax-highlighted code blocks with one-click **Copy**, lazy-loaded **Mermaid diagrams** (**Diagram / Source** toggle), air-gapped **sandboxed HTML & SVG previews** (`<iframe sandbox="">` with `default-src 'none'` CSP), and collapsible **`<think>`** reasoning traces. All HTML is sanitized with `DOMPurify` and external tracking `<img>` URLs are stripped.
- **Opt-in searchable local chat history:** History starts **off by default** (ephemeral / in-memory only). Click **History** in the Chat toolbar and turn on **Save chats locally** to persist threads privately (`0700`/`0600`) on this device only—never synced over P2P—with instant full-text search, match snippets, inline rename, delete, and **Clear All Saved Chats**. In Tor / TailsOS mode, history is automatically hard-locked to RAM-only.
- **Stop cancels immediately:** Clicking **Stop** cancels the in-flight request, closes the upstream HTTP stream to `lucidd` (and any remote peer stream), or immediately frees your spot if you were waiting in the Prompt Queue. Stopped replies stay visible as partial output and are excluded from future prompt context.
- **Copy:** One-click copy on any assistant reply, any code block, or the whole transcript.
- **Local Only toggle (Power Mode):** Sends `X-Lucid-Local-Only: true`. `lucidd` refuses remote peer routing *and* refuses local RPC-offloaded models when **Local Only** is checked.

## Built-in Tools, Skills, and Visual MCP (zero JSON editing)

Click **Tools & Skills** in the Chat toolbar to manage everything visually—no config files to edit by hand:

- **Built-In Tools (1-click toggles):**
  - **Date & Time** and **Calculator** (pure-Rust arithmetic evaluator; optional auto-approve).
  - **Web Search (DuckDuckGo)** and **Web Fetch**: zero API keys, SSRF-blocked against loopback and private LAN IPs. When **Tor / TailsOS mode** is active, both route fail-closed over `socks5h://` (remote DNS inside Tor) targeting **DuckDuckGo's official `.onion` service** and supporting `.onion` page fetches.
  - **Local Folder Reader**: pick approved folders with your native OS folder picker (canonicalized paths block `..` and symlink escapes).
- **Skills:** Toggle starter skills (`/concise`, `/diagram`, `/research`), create your own with **+ New Skill**, or click **Import `SKILL.md`…** to load Markdown skills with YAML frontmatter. Trigger any skill on demand by starting your prompt with `/<trigger>`.
- **Visual MCP Connector (MCP `2026-07-28` dual-era engine):** Click **+ Add Server** (persistent local stdio or Streamable HTTP) or **Import from Apps** (1-click discovery from Claude Desktop, Cursor, and Antigravity), click **Test & Discover** to probe tools (`server/discover` with automatic fallback to legacy `2025-11-25`..`2024-11-05` MCP servers), and check only the exact tools you want enabled. External MCP subprocesses and HTTP endpoints lock off automatically in Tor / TailsOS mode so third-party binaries cannot bypass `socks5h://`.
- **Web Browser Auto-Launcher (Chrome DevTools MCP):** Enable browser control in one click without hand-writing Chrome flags. LUCID auto-detects installed Chromium browsers (**Chrome, Microsoft Edge, Brave, Vivaldi, Chromium**, plus custom executable paths)—including chromeless auto-detect and automatic **Windows Microsoft Edge CDP auto-launch** on Windows systems where Chrome is not installed. Pick a tool level (`Slim`, `Basic`, `All`, `Custom`) and session mode (`Visible`, `Persistent`, `Attach`, `Headless`); see [Built-in MCP 2026-07-28 engine and Web Browser MCP](apps-and-agents.md#6-built-in-mcp-2026-07-28-engine-and-web-browser-mcp).
- **Managed Portable Node.js LTS (`v24.23.0`):** On machines without a system Node.js installation, Tools & Skills Hub offers a 1-click install of a private, portable **Node.js `v24.23.0` LTS** runtime to power `npx`-based MCP servers (such as Web Browser / Chrome DevTools). Downloads allow only `https://nodejs.org`, verify exact compile-time pinned SHA-256 hashes (zero runtime `index.json` TOFU), swap atomically with rollback, and stay disabled in Tor / TailsOS mode.
- **Receipt-verified approval cards:** `lucidd` only releases tool calls after the Ed25519 execution receipt verifies, and Desktop Chat shows an inline **Allow Once / Allow for This Chat / Deny** card with exact JSON arguments before executing web, file, browser, or MCP tools locally on your machine.

## Sharing smoothly with the Prompt Queue

When several friends or family members chat with the same GPU at the same time—or when a background coding agent is busy—LUCID does **not** drop requests or interrupt someone else's reply.

- Requests line up fairly in arrival order (FIFO) while one active GPU job runs at a time, preventing double-booked `llama-server` hangs.
- While waiting, Desktop Chat shows **`Waiting for an open slot (position N of M)`** and Activity Monitor displays the live queue badge and depth.
- Clicking **Stop** cancels your wait immediately and moves everyone behind you forward.
- Your own local prompts always keep reserved waiting slots so remote peers can never lock you out of your own machine.

See [Operator policy and safety controls](operator-policy.md#fair-prompt-queue-and-remote-concurrency) and [HTTP API reference](http-api.md#prompt-queue-and-busy-responses) for queue caps (`16` total, `4` local-reserved, `2` per peer, `120s` wait cap, `503 + Retry-After: 5`).

## Watching live traffic with Activity Monitor

Click **Monitor** in the top bar (or **Activity Monitor** in the menubar/tray helper—available in both Power Mode and Simple / Client Mode) to open the **compact, resizable floating Activity Monitor** HUD. Resize and tuck it into any screen corner, and click **Pin** (`Pin` / `Pinned`) in the monitor header to keep it floating on top of other windows while you work. It enforces **strictly metadata-only privacy**: it never captures or displays prompt text, reply text, PeerIds, or IP addresses.

Toggle between two live views at the top of the monitor window:

- **`Metrics` view:** Live request stream (including inbound `Circle · …` jobs served for enrolled circle devices), token throughput, loaded/resident models, Prompt Queue counters (active, queued, served, timed out), GPU slice distribution (`Helper 1 · 2 slices`, `This Device · <BACKEND>` slice count, and quorum badge such as `10 / 10 slices` or `7 / 10 slices · waiting`), slice hydration progress, `/phase/shard-rpc/2.0.0` wire-dedup byte savings, and per-helper encrypted RPC bandwidth when pooling GPUs.
- **`Flow` view:** Live **Status Topology Flowchart** (`Local Client` or `Circle Client → LUCID Coordinator → This Device · <BACKEND>` plus `Helper 1..N` or delegated `Remote Peer` nodes) with animated outbound/inbound connectors, live RTT-aware connection path badges (`LAN <ms>`, `WAN <ms>`, `DCUtR <ms>`, `Relay <ms>`, `Offline`), live slice badges (`Helper 1 · 2 slices`, `10 / 10 slices` quorum pill on the coordinator), and round-trip stage flow.

## Context window sizing and memory headroom

By default, LUCID runs local `llama.cpp` models with an **`8K` context window** (`8,192` tokens)—fast and lightweight for everyday chat. For coding agents or long documents, open **Settings & Safety → Context Window** and pick a larger preset:

| Preset | Best For | Memory / Headroom Guidance |
|---|---|---|
| **8K (Default)** | Everyday chat & quick Q&A | Minimal KV-cache overhead; works on almost any GPU or laptop. |
| **16K** | Medium conversations & short files | Low extra memory overhead. |
| **32K (Coding)** | **Recommended for coding agents** (Pi, OpenCode) | Comfortable room for repo context and multi-step tool calls. |
| **64K** | Long documents & large codebases | Moderate extra RAM/VRAM; check headroom on 16 GB GPUs. |
| **128K (High VRAM)** / **256K (Max VRAM)** | Very long transcripts & full-book analysis | **High memory:** FP16 KV cache at `128K`–`256K` uses ~`16`–`64+ GiB` extra RAM/VRAM and may OOM smaller cluster helpers. |

### Built-in context management & reply length limits

Long conversations, pasted screenshots, and multi-step Web Browser / MCP tool loops are managed automatically inside Desktop Chat:

- **Live Context Gauge:** The composer bar and **Chat Info** modal display live `used / max` tokens calibrated from each reply's real `prompt_tokens` count (excluding image-bearing calibration samples so vision token spikes never skew text estimates), transitioning neutral → amber (`>= 75%`) → warning (`>= 90%`).
- **One-click Compact & `/compact`:** Summarize earlier turns with the active model while keeping the most recent turns verbatim. Your full scrollback stays intact behind a non-destructive **"Compacted earlier turns"** divider, and the generated summary is strictly sent as untrusted conversation history—never elevated to `system` authority.
- **Old image pruning:** Only the most recent image-bearing message re-sends its base64 image payload; earlier image turns pass a compact text placeholder so vision chats stay fast over both local GPUs and encrypted peer links.
- **Pre-flight & tool-loop guard:** Optional auto-compaction (reserving room for your configured reply length) plus in-flight tool-result trimming keep multi-page Web Browser and MCP loops inside `8K`/`16K` windows; if a request still cannot fit, Chat stops cleanly with an actionable message instead of failing mid-stream.
- **Configurable Reply Length (`1K`–`16K`) & Continue:** Open **Settings & Safety → Reply Length** to set your local reply cap (`1024`–`16384` tokens; `16K` requires a `32K+` Context Window, and every wire request automatically caps output to the room left in the window). Remote peer relays remain strictly bounded to **`8192`** tokens. Whenever a reply hits its cap (`done_reason: "length"`), Chat displays a subtle notice with a one-click **Continue** action.

### Quantized KV Cache (`q8_0`) — opt-in

Right below **Context Window**, you can turn on **Quantized KV Cache (`q8_0`)** (**off by default**):

- **What it does:** Stores `llama-server`'s key/value cache in `q8_0` (`--cache-type-k q8_0 --cache-type-v q8_0`), cutting KV-cache RAM roughly in half—so much larger contexts (`32K`–`256K`) fit on your local GPU or across fewer cluster slices, at a small precision trade-off.
- **Safe restart & rollback:** Changing either **Context Window** or **Quantized KV Cache (`q8_0`)** restarts the local engine automatically (skipping GGUF re-hashing thanks to signed hash caching). Desktop tests the new setting *before* saving it to disk; if the engine fails to restart, LUCID automatically rolls back to your previous setting and restarts cleanly.
- **CLI flag:** Pass `--llama-ctx-size <TOKENS>` and `--llama-kv-cache-q8` when running `lucidd` directly.

## Reading trust badges

Every reply displays provenance badges derived directly from verified HTTP headers and terminal NDJSON evidence (the Desktop Rust backend rejects unearned badges):

| Badge (`X-Lucid-Trust-Label`) | Meaning |
|---|---|
| `local` | Executed entirely on your own machine. |
| `remote-pending` | Streaming from an invited peer; terminal Ed25519 receipt has not been checked yet. |
| `remote-receipt-verified` | Stream completed and the peer's Ed25519 `SignedReceipt` matched the job manifest, delivering `PeerId`, and replayed SHA-256 token commitment. |
| `remote-spot-checked` | Verified receipt **plus** a deterministic redundant spot-check peer returned an agreeing commitment. |
| `trusted-circle-sharded` | Executed across your own opted-in Tier-1 Trusted-Circle GPUs. |

In **`v0.3.0`**, LUCID Desktop also separates **Route** (`Local`, `Trusted Circle`, or opt-in `Public Pool · Pseudonymous`) from **Verification** (`Receipt Verified`, `Canary Qualified`, or `Unverified`) so you always see both *where* a prompt went and *what* was verified:

- **Private chats never spill to strangers:** Desktop sends `X-Lucid-No-Public-Fallback: true` on every Local and Trusted Circle chat so private system prompts, custom instructions, skills, or history can never silently fall back to a public provider.
- **One-click Starter Models:** On a fresh install with zero local models, the empty welcome screen and **Models → Text** recommend a SHA-256-verified starter Text or Vision model sized for your device's RAM.

> [!NOTE]
> A verified receipt proves *which peer* generated the exact tokens you received and that they were not modified in transit. It does not hide your prompt from the serving peer or prove the peer's hidden weight quantization. See [Cryptography, receipts and verification](cryptography-and-receipts.md).

## Try LUCID in your browser (Web Chat)

Want to try live LUCID community inference immediately with zero installation or login? Open **[https://chat.phasebased.net/](https://chat.phasebased.net/)** (US East) or **[https://eu.chat.phasebased.net/](https://eu.chat.phasebased.net/)** (EU Frankfurt) on desktop or mobile:

- **Zero login, zero prompt logging:** The hosted gateway runs `lucidd --mode consume-only --ephemeral-identity --web-gateway-listen` with no accounts, no cookies, no analytics, and no server-side chat logs.
- **Live SSE catalog & `Cluster Verified` pulse:** New volunteer providers and opted-in Trusted Circle clusters appear automatically in the composer's **Model menu** over `/api/gateway/events`, alongside live pooled GPU capacity.
- **Cryptographic `Ed25519 Receipt Verified` badges:** Every completed reply verifies the serving peer's Ed25519 `SignedReceipt` and SHA-256 token commitment, displaying an emerald shield badge (`Receipt Verified` or `Spot-Checked`) and exact latency.
- **Opt-in `Web` search, `https://` URL fetch & BYOK search keys:**
  - Toggle **Web** in the composer to let the gateway fetch public `https://` URLs you paste (e.g. *"Load https://phasebased.net and summarize"*) or retrieve live public news/reference excerpts—displayed as clickable source chips above the reply.
  - Volunteer AI peers stay **100% text-only**: web grounding runs strictly on the gateway behind DNS-pinned HTTPS port-443 SSRF guards and an `<untrusted_web_context>` prompt-injection boundary.
  - Click **Key** next to **Web** to optionally bring your own **Brave Search** or **Tavily** API key for full-web results. Keys live strictly in your browser tab's `sessionStorage`, are sent only on hop 0 to the hardcoded provider API host, and are **never stored, logged, or sent to AI peers**. On a follow-up such as "who are the members?", the answering model first writes a search that names the subject, so the search provider sees a few words from earlier in your chat and not only your last message. A question that is complete on its own, such as "what is the population of Tokyo?", is searched without words from earlier; LUCID can tell this only in English. "Search again" and "check that" search your earlier question. The search used is shown with the reply. That extra request carries short excerpts of your last few messages and goes to the same volunteer that answers. **Verify** sends the volunteer checking the reply only your question, that search and the reply, not the rest of the chat.
- **Opt-in local browser history (IndexedDB):** Open the top-left **Chats** sidebar and flip **Save chats in browser** ON to store conversations privately in your browser's local IndexedDB (`lucid_web_chats_v1`). It is **OFF by default**, and toggling it off wipes saved chats immediately.
- **Privacy note:** Just like any public pool turn, the volunteer node running your model sees your prompt and active chat history—do not paste sensitive data into the public web chat. Click **Get LUCID** to run privately on your own hardware and invited Trusted Circle.

## Using the Open Public Community Pool (optional, default-OFF)

Both public-pool controls start strictly **OFF** (`false`) in `v0.3.0` and are completely independent from your private Trusted Circle:

### 1. Chat using community GPUs (great for thin laptops / zero local downloads)
1. Open **Settings → General** (or the Welcome onboarding sheet) and enable **Chat using the public community pool** (`public_consume_enabled = true`).
2. **Phase B4 Ephemeral Transport:** LUCID Desktop automatically spins up a dedicated outbound-only in-memory `libp2p` transport with a fresh ephemeral identity (`Ephemeral transport active · PeerId isolated`)—so volunteer providers never see your persistent Trusted Circle `PeerId`.
3. In the Chat model picker, select any model labeled **`Public Pool · Pseudonymous`**.
4. Type your prompt—LUCID routes strictly to canary-qualified, non-quarantined community peers ranked by integrity & reputation band first, then load, direct connection path, ping RTT, and throughput.
5. Safety lockouts on public turns: local tool execution, custom private system instructions, images/WAV/PDF attachments, and multi-stranger prompt spraying are hard-disabled on public turns, and your private Local / Trusted Circle chats still carry `X-Lucid-No-Public-Fallback: true`.

### 2. Contribute idle GPU capacity to the community pool
1. Make sure you have at least one local text model installed (e.g. via **Models → Text** one-click starter downloads) and GPU sharing enabled.
2. Open **Settings → General** and enable **Contribute idle GPU capacity to the public pool** (`public_donate_enabled = true`).
3. **Your own work always wins:** LUCID's GPU scheduler enforces `Local > Trusted Circle > Public Pool` (`acquire_preempting_public`)—any local prompt or invited circle request preempts public strangers immediately. Public requests are restricted to whole-model text-only inference (no tools, no images, no GPU sharding, no blob pulls, no WASM). Turning the toggle off stops in-flight public drains immediately.

## Joining a trusted circle

Serving nodes are **default-deny**: uninvited peers cannot run jobs on your GPU. Circle access works through single-use `lucid://join/...` invitations.

### On the sharing machine (create an invite)

- **Desktop app:** Click **Share Invite** to mint a one-time link (default 30-minute expiry, configurable up to 1 hour).
- **CLI:**
  ```bash
  lucidd invite --ttl-seconds 1800
  ```

Each invitation embeds a signed descriptor and an ephemeral delegation seed (which is never stored in the ledger or published to the DHT). Invitations are single-use and grant up to 24 hours of circle authorization by default.

### On your machine (accept an invite)

- **Click a link or `.lucidinvite` file:** LUCID Desktop registers the `lucid://` URL scheme and `.lucidinvite` file association on macOS, Linux, and Windows—clicking either opens the **Join Invite** dialog pre-filled.
- **Paste manually in Desktop:** Click **Join Invite** (the input field is masked like a password) and confirm.
- **CLI:**
  ```bash
  lucidd join "lucid://join/..."
  ```

Behind the scenes, your node publishes a doubly signed `EnrollmentRequest` to the issuer's DHT mailbox and polls for a signed `Approval` (typically completing in 3–6 seconds). Once approved, the issuer's models appear in your sidebar and `/api/tags`.

## Connecting Open WebUI, Pi, OpenCode, and other tools

Point any Ollama-compatible or OpenAI-compatible tool at LUCID's loopback HTTP address:

- **LUCID Desktop sidecar:** `http://127.0.0.1:11435` (click **Copy API Address** in the model detail pane, or click **Open WebUI ↗** after configuring its URL in Settings)
- **Standalone `lucidd` CLI:** `http://127.0.0.1:11434`

Ready-to-paste configs for **Open WebUI** (with native tool calling + Docker `host.docker.internal`), **`Pi 1.6.1`**, **`OpenCode 2.4.2`**, **Hermes Agent**, and LUCID Desktop's **MCP `2026-07-28` / Web Browser MCP** live in [Connect Open WebUI, Pi, OpenCode, Hermes & MCP](apps-and-agents.md).

Example streaming chat via `curl`:

```bash
curl -s http://127.0.0.1:11434/api/chat \
  -H "Content-Type: application/json" \
  -d '{
    "model": "my-model",
    "messages": [{"role": "user", "content": "Say hello in one sentence."}]
  }'
```

Force local-only execution from any client by adding `-H "X-Lucid-Local-Only: true"`. See the complete [HTTP API reference](http-api.md) for all endpoints, parameters, and headers.
