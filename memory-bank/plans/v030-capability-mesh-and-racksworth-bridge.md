# Phase / LUCID `v0.3.0` Vision & RFC: Capability-Routed Multimodal Mesh, Virtual Cluster Providers & the Racksworth `"Share with LUCID"` Bridge

**Status:** Draft Architectural RFC (Post-`v0.2.0` Planning)  
**Date:** 2026-12-09  
**Baseline:** `v0.2.0` stable (`06d812b`) + Racksworth `1.0.1` (build 77, 8-modality local Mac engine)

---

## 1. The Core Vision

Today, users think about local and decentralized AI in separate buckets—one window for Chat, another for Images, another for Audio/Voice, another for 3D, Video, or Music—and every machine must install every model locally.

**The `v0.3.0` vision collapses all of that into a single, calm interface:**

1. **One Chat Box:** The user opens LUCID Chat (or the stateless Web Chat Gateway), picks a chat model provided by their own device, a Trusted Circle, or the ranked Public Community Pool, and simply asks for what they want.
2. **Transparent Multimodal Composition:** If answering requires generating or editing an image, removing a background, running OCR on a PDF, transcribing or synthesizing voice, translating text, generating a `.glb` 3D mesh, rendering a short video clip, or composing music, LUCID transparently routes *just that sub-job* to the highest-ranked peer or cluster advertising that capability—and renders the Ed25519 `SignedReceipt`-verified artifact **inline right inside the reply** with a quiet provenance chip (e.g., `Text: Trusted Circle · Image: Public Pool (Verified, 4.1s) · 3D: Local`).
3. **Ecosystem Plug-In (`"Share with LUCID"`):** Instead of re-implementing 15 heavyweight Python/MLX/diffusion/audio/video pipelines inside Rust, specialized local studios like **Racksworth** expose a single opt-in **"Share with LUCID"** toggle that registers their ready local capabilities with the host's `lucidd` daemon over an authenticated loopback bridge. `lucidd` handles all P2P transport, Trusted Circle ACLs, optional Public Pool preemption, canary/reputation ranking, content-addressed artifact delivery, and receipt signing.

---

## 2. Three Architectural Pillars

### Pillar 1 — Cluster-as-a-Single-Virtual-Provider ("Federation of Trusted Circles")

**Problem solved:** Tier-1 GPU sharding (`ggml-rpc` over `/phase/shard-rpc/2.0.0`) requires SSH-equivalent peer trust among enrolled machines, so untrusted public GPU sharding remains fail-closed. Yet many homelabs, families, and research labs already pool 2–4 machines (e.g., 121.5 GiB pooled VRAM running an 81 GB `DeepSeek-V4-Flash` model) inside a private Trusted Circle.

**Design:**
- A Trusted Circle **coordinator** node can opt in (`public_donate_cluster_models = true`, default `false`) to advertise a sharded model it orchestrates across its own enrolled helpers as **a single logical whole-model provider** on the Public Community Pool (`phase-lucid-public-v1`).
- **Hard security boundary:** Strangers **never** speak `ggml-rpc` and **never** discover or dial helper peers. All external traffic terminates at the coordinator's hardened whole-model text-only ingress (`JobSpec::Inference`, rate limits, stripped backend errors, `Local > Trusted Circle > Public Pool` preemption, single Ed25519 `SignedReceipt` signed by the coordinator).
- **Analogy:** Like BGP Autonomous Systems—tight raw GPU pooling *inside* each trusted cluster; safe, verifiable high-level `JobSpec` calls *between* clusters.
- **Result:** Massive 70B–400B+ open-weight models become safely available on the Public Pool **immediately**, without waiting for Tier-2 untrusted activation sharding.

---

### Pillar 2 — Transparent Cross-Peer Capability Routing in LUCID Chat

**Problem solved:** Today (`v0.2.0`), LUCID Desktop Chat's `generate_image` tool only executes against local/Trusted-Circle LUMEN on the active cluster, and other modalities (OCR, transcription, translation, TTS, 3D, video, music) are not routable capabilities.

**Design:**
- **Unified Capability Catalog in `phase-protocol`:** Extend `JobSpec` (or add a typed `JobSpec::Capability(CapabilityRequest)` envelope) with versioned, strongly typed capability IDs, strict MIME allowlists, and bounded input/output byte caps (zero arbitrary code execution or raw compute graphs).
- **Reusing `CandidateRankKey` per Capability:** When a chat model invokes a capability (e.g., `image.generate`), `lucidd`'s router (`crates/lucidd/src/router/mod.rs`) resolves candidate peers advertising that exact `(capability_id, model_cid)` using the exact `v0.2.0` ranking hierarchy:
  1. **Scope preference:** `Local` → `Trusted Circle` → opt-in `Public Pool` (strictly blocked on private chats carrying `X-Lucid-No-Public-Fallback: true` unless the user explicitly clicks *"Allow Public Pool (Pseudonymous) for this action"* on the inline approval card).
  2. **Within scope (`CandidateRankKey`):** Integrity tier → 10-point reputation score band → in-flight load → connection path (`Direct > DCUtR > Relayed`) → passive ping RTT → observed throughput.
- **Artifact Plane & Inline Chat Renderers:**
  - Binary outputs (`.png`, `.wav`, `.mp4`, `.glb`, `.svg`) transfer over `/phase/blob/1.0.0` (whole-file SHA-256 verified) bound to the `SignedReceipt` commitment hash.
  - LUCID Desktop Chat renders verified inline cards: images (with Original/Edited toggle), audio/music players, muted hover-play video players, interactive sandboxed 3D `.glb` viewers, and OCR/transcript disclosures—each showing an honest **Route + Verification** chip.

---

### Pillar 3 — The Local Capability Bridge (`"Share with LUCID"` in Racksworth)

**Problem solved:** Racksworth (`1.0.1`, build 77) already ships pinned, Observatory-benchmarked, Apple-notarized local Mac engines across **8 modalities** with short-lived authenticated loopback inference and macOS memory-pressure guards. Rebuilding all of those inside `lucidd` would bloat the Rust daemon and duplicate maintenance.

**Design — Authenticated Loopback Worker Registration (`127.0.0.1` / Unix Domain Socket):**
1. **Opt-In Checkbox in Racksworth:** In **Racksworth → Settings → Sharing** (strictly OFF by default):
   - `[ ] Share ready capabilities with LUCID`
   - Sub-scope selector: **`My Trusted Circle Only` (default)** vs. **`Trusted Circle + Public Community Pool (idle only)`**
   - Per-capability checkboxes (only installed, verified Racksworth setups are selectable; Apple Intelligence / non-redistributable system models stay strictly excluded unless explicitly permitted by license).
2. **Registration Handshake (Fail-Closed):**
   - Racksworth authenticates to local `lucidd` using a dedicated scoped loopback bridge token (`0600`, separate from Desktop's full admin control token) or Unix domain socket with peer-UID verification (`SO_PEERCRED` / `LOCAL_PEERCRED`).
   - Racksworth posts a signed/static capability manifest listing: `capability_id`, `model_id` / pinned artifact digest, `input_schema` (max bytes + allowed MIME types), `output_mime`, estimated VRAM/unified-memory footprint (`memory_profiles.json`), and a local loopback callback URL + per-session HMAC/Bearer secret.
   - `lucidd` heartbeats Racksworth every 15s; if Racksworth quits, crashes, or triggers a macOS memory-pressure warning, `lucidd` withdraws those capability advertisements immediately (≤ 1s on explicit unregister).
3. **Unified Preemption & Memory Safety:**
   - Racksworth's **Memory Reserve** and LUCID's **`SlotQueue::acquire_preempting_public`** coordinate via a single local reservation lease: if the user opens Racksworth interactively or runs a local LUCID chat, any in-flight public bridged job is cancelled immediately (`DELETE /v1/bridge/jobs/<id>`).
   - **Zero arbitrary code or filesystem paths:** All inputs cross the bridge as typed JSON + in-memory/temp-scoped validated blobs (MIME magic-byte verified, size-capped). Racksworth never receives remote shell strings, URLs to fetch, or client filesystem paths.

---

## 3. Exact 1:1 Capability Taxonomy (Mapped to Racksworth's 8 Modalities)

| Modality | Capability ID | Racksworth Engine / Pinned Model(s) | Input → Output | Public-Safe? |
|---|---|---|---|---|
| **Text / Translate** | `text.translate` | `Hy-MT3-7B Q8` (`translation.py`) / `Qwen3.5 4B` | `{text, src, dst}` → `{text}` | Yes (whole-job text) |
| **Audio (ASR)** | `audio.transcribe` | `Whisper base.en` / `Nemotron ASR` (`sound.py`, `lab_asr.py`) | Audio blob (≤ 25 MiB) → `{text, segments}` | Yes (opt-in; warn audio leaves device) |
| **Audio (TTS)** | `audio.speak` | `Piper LJSpeech` (`sound.py`) | `{text, voice}` (≤ 4 KB) → `audio/wav` | Yes |
| **Images (Gen)** | `image.generate` | `FLUX.3 Klein`, `Qwen-Image-2.1 Turbo`, `SDXL`, `SD 1.5` (`lab_image.py`, or native LUMEN) | `{prompt, size, seed}` → `image/png` | Yes (opt-in; separate from text) |
| **Images (Edit / Repair)** | `image.edit`, `image.inpaint` | `FLUX.2/3 Klein` (`image_edit.py`, `image_repair.py`) | PNG (+ optional mask) + prompt → `image/png` | Trusted Circle first → opt-in Public |
| **Images (Cutout)** | `image.remove_background` | Apple Vision (`image_cutout.py`) | PNG/JPEG (≤ 4096 px) → RGBA `image/png` | Yes (check Apple license for Public) |
| **Images (OCR)** | `document.ocr` | `Granite-Docling V2 2B` (`lab_ocr.py`) | PNG/JPEG/PDF pages → Markdown text | Trusted Circle first (docs are sensitive) |
| **Images (Caption / SVG)** | `image.describe`, `image.svg` | `SmolVLM` / `Qwen3.6` (`svg_art.py`) | Image or prompt → text / sanitized SVG | Yes |
| **3D** | `mesh3d.generate` | `Inkling-2-Mini` (`mesh_inference.py`, `mesh_art.py`) | `{prompt, parts_spec}` → `model/gltf-binary` (`.glb`) | Yes (validated `.glb` header) |
| **Video** | `video.generate` | `LTX-2.5 distilled` (1280×704 24fps + audio), `AnimateDiff` (`lab_video.py`) | `{prompt, duration}` → `video/mp4` | Trusted Circle first (high GPU cost) |
| **Music** | `music.generate` | `MiniMax-Music3`, `MusicGen Small` (`lab_music.py`, `sound.py`) | `{style, lyrics}` → `audio/wav` | Yes (respect non-commercial weight notices) |

---

## 4. Security & Privacy Invariants (Non-Negotiable)

1. **Zero Silent Privacy Spillover:** Private `Local` or `Trusted Circle` chats keep `X-Lucid-No-Public-Fallback: true`. Routing any sub-capability (especially audio recordings, photos, or PDFs for OCR) to a Public Pool stranger requires explicit user consent (either global opt-in for that modality OR a per-action inline approval card clearly stating `Public Pool · Pseudonymous`).
2. **Strict Output Sanitization:**
   - SVGs render inside `<iframe sandbox="">` with `default-src 'none'` CSP (never inline DOM injection).
   - `.glb` 3D previews validate strict glTF 2.0 binary magic (`glTF`) with zero external URI texture fetches (`data:`/embedded buffers only) inside a sandboxed viewer.
   - Images, audio, and video validate magic bytes and maximum decoded dimensions before rendering.
3. **License Hygiene on Public Donation:** Models with non-commercial or OS-bound weights (e.g., CPU MusicGen noncommercial weights, Apple on-device Intelligence) must carry a `public_share_eligible: bool` flag in the capability manifest so Racksworth / `lucidd` never accidentally exposes restricted models to the public pool.
4. **Scoped Bridge Auth & Preemption:** The Racksworth ↔ `lucidd` bridge uses its own least-privilege token/socket (cannot mint invites, change `policy.toml`, or read chat history) and honors immediate cancellation on local preemption or macOS memory pressure.

---

## 5. Phased Delivery Roadmap (`v0.3.0`)

- **Phase C1 — Cluster-as-Virtual-Provider + Cross-Peer LUMEN Image Routing:**
  - Allow a Trusted Circle coordinator to advertise a pooled Tier-1 sharded text model as one safe whole-model public provider (opt-in, default-OFF).
  - Route Chat's `generate_image` tool across `Local → Trusted Circle → (opt-in) Public Pool` LUMEN providers using `CandidateRankKey`, with inline provenance chips.
  - *Immediate UX payoff:* Open chat on a thin laptop → chat on a pooled 81 GB cluster → ask for an image → get an inline verified PNG from another peer transparently.
- **Phase C2 — `lucidd` Local Capability Bridge Protocol + Racksworth `"Share with LUCID"` Checkbox:**
  - Define the versioned loopback bridge contract (`/api/lucid/bridge/register`, `/heartbeat`, `/jobs`, `/cancel`) with scoped token / Unix socket auth and preemption hooks.
  - Ship the **"Share with LUCID"** checkbox in Racksworth for `image.generate`, `audio.transcribe`, `audio.speak`, `text.translate`, and `mesh3d.generate` (Trusted Circle first, opt-in Public Pool second).
- **Phase C3 — Unified Inline Multimodal Renderers & Remaining Modalities (`video.generate`, `music.generate`, `document.ocr`, `image.edit`):**
  - Add sandboxed inline audio player, muted-hover video card, and `.glb` 3D viewer in LUCID Desktop Chat + Web Chat Gateway.
  - Add per-modality canary probes and cross-model adversarial security audit (3-model protocol per `memory-bank/projectRules.md`) before promoting any non-text public capability.
