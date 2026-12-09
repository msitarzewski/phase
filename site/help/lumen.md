# LUMEN: decentralized image generation and editing

**LUMEN** is Phase's decentralized image generation and reference-image editing workload. Built directly on the Apache-2.0 Phase substrate alongside [LUCID](install.md), LUMEN brings verified local and Trusted Circle diffusion into LUCID Desktop using the same Ed25519 node identities, signed job manifests, streaming progress commitments, and default-deny peer authorization.

> [!NOTE]
> **Live-verified on `main` (staging for `v0.2.0`):** First-party LUMEN image compute (`crates/lumend`, `lucidd` `image_engine` + trusted-circle cluster offload with default `share_images = false`, compile-time SHA-256-pinned managed `sd-cli` runtime across 3 distributions / 70 verified member digests, and **one-click SHA-256-verified downloads** for **SD 1.5**, **FLUX.3 Klein**, and **Qwen-Image 2.1 Turbo** inside LUCID Desktop's unified **Models (`Text | Images`)** modal) is merged on `main` and live-verified end-to-end across all three models—including `flux3-klein` reference-image editing, multimodal Vision inspection, two-Mac distributed diffusion, and instant mid-job revocation. It is **not yet bundled in `v0.2.0-rc46` default public installers** while native Windows/Linux ACL qualification and final `v0.2.0` installer packaging finish.

## Architecture on the Phase substrate

LUMEN reuses every cryptographic and networking primitive of the Phase core without introducing a separate account system, central broker, or trust model:

- **Typed workload (`JobSpec::ImageGen`):** Clients submit image generation and editing jobs inside an Ed25519-signed `SignedManifest<JobSpec>` specifying the prompt, optional negative prompt, seed, resolution, step count, guidance scale, target model profile, and optional reference-image content identifier (CID).
- **Verified artifact plane:** Both the `stable-diffusion.cpp` (`sd-cli`) runtime binary and every model component—diffusion checkpoints, text encoders, VAEs, and input reference PNGs—are addressed and verified by **SHA-256 CID** before execution. No unverified binary or weight file is launched.
- **Streaming progress and signed receipts:** As denoising steps progress, workers emit bounded `JobEvent::Progress` updates and preview frames, fold output bytes into `CommitmentAccumulator`, and close the job with a terminal Ed25519 `SignedReceipt`. Clients verify the receipt signature and output commitment before presenting or exporting the final image.
- **Distributed GPU diffusion (`/phase/shard-rpc/leased/1.0.0`):** When pooling GPUs across enrolled Trusted Circle machines, coordinators inspect signed capacity offers (`/phase/capacity-offer/1.0.0`) and lease remote helper memory over Noise-encrypted `/phase/shard-rpc/leased/1.0.0` streams.

## Reviewed model profiles

LUMEN qualification targets three curated profiles spanning lightweight baseline generation, reference-image editing, and fast distilled synthesis:

| Profile | Capabilities | Download Size & Setup | Verification Scope |
|---|---|---|---|
| **SD 1.5** | Text-to-image | `3.97 GiB` — one-click verified download in **Models → Images** | Pinned `sd-cli` runtime + checkpoint SHA-256 CID + SafeTensors header check. |
| **FLUX.3 Klein** | Text-to-image + **PNG reference-image editing** | `6.35 GiB` — one-click verified download in **Models → Images** | Pinned `sd-cli` runtime + diffusion weights, text encoder, VAE, and reference PNG SHA-256 CIDs. |
| **Qwen-Image 2.1 Turbo** | Text-to-image (distilled) | `9.34 GiB` — one-click verified download in **Models → Images** | Pinned `sd-cli` runtime + diffusion weights, text encoder, and VAE SHA-256 CIDs. |

All multi-component bundles download over HTTPS strictly from allowlisted ungated HuggingFace origins with live progress, cancel, exact SHA-256 + GGUF/SafeTensors header verification, and automatic managed disk cleanup on remove.

## Shared GPU arbitration and Trusted Circle pooling

Running text models and diffusion models on the same GPU without coordination leads to VRAM exhaustion, driver resets, or stalled inference streams. LUMEN solves this directly in the daemon scheduler:

- **Exclusive GPU arbitration (`SlotQueue::acquire_preempting_public`):** Before launching a diffusion pass, LUMEN acquires exclusive ownership of the local GPU while immediately preempting any lower-priority public-pool text job. Active local/Trusted Circle text inference (`llama.cpp` or MLX) and LUMEN diffusion jobs never double-book VRAM on the same machine.
- **Distributed GPU diffusion across Trusted Circle helpers:** Helpers that opt into a Trusted Circle advertise available VRAM via signed `/phase/capacity-offer/1.0.0` records. For larger profiles or multi-GPU setups, the coordinator leases helper capacity over `/phase/shard-rpc/leased/1.0.0`—enforcing the same default-deny enrollment allowlist and encrypted Noise transport used by [Tier-1 Trusted-Circle sharding](trusted-circle-sharding.md).

## Chat-first UX in LUCID Desktop

LUMEN integrates directly into LUCID Desktop's chat workspace rather than forcing users into a separate node-graph tool:

- **Unified `Models (Text | Images)` modal & Settings:** Install or verify the pinned `sd-cli` runtime in **Settings → Images** (shows a green **Verified** badge once ready), flip **Allow Chat to Generate Images**, and download curated models in one click inside **Models → Images**.
- **Inline previews and explicit PNG export:** Verified image outputs render inline inside the chat stream. Images are not silently written across your filesystem; saving a generated or edited image requires an explicit **Export PNG** action.
- **Tor / TailsOS safety gate:** LUMEN image generation and remote diffusion helpers are **gated off when Tor / TailsOS mode is active** until end-to-end Tor-safe transport, metadata isolation, and artifact qualification are complete.

## Current qualification status

LUMEN is merged and live-verified end-to-end on `main` across all three curated profiles (**SD 1.5** 512×512, **FLUX.3 Klein** 1024×1024 txt2img + img2img reference edit, and **Qwen-Image 2.1 Turbo** 1024×1024, plus multimodal Vision inspection and two-Mac distributed diffusion with default-deny refusal, mid-job revocation, and recovery), and is **staging for final `v0.2.0` installers** (not yet bundled in `v0.2.0-rc46`).

What is now verified on `main` (`79af763`):
- **Compile-time SHA-256-pinned managed `sd-cli` distribution (`managed-runtimes.json`):** 3 upstream distributions (`master-1195-f036d77`) with 70 verified archive & per-member digests, strict HTTPS origin allowlist, zip-slip/symlink/size-bomb defenses, explicit `confirm_permission: true` + native Desktop dialog, Unix directory `sync_all()` durability, and pre-spawn full distribution verification. Arbitrary executable URLs or paths over HTTP/IPC remain strictly rejected.
- **Auto-route local fallback & lifecycle hardening:** When Cluster mode is enabled with a local-only managed runtime, `Auto` routes cleanly to local execution while explicit distributed requests are refused; helper GPU leases remain held until child process reaping succeeds; Tor / TailsOS mode fails closed across image APIs and runtime downloads; Windows managed provisioning fails closed pending native Windows ACL qualification.

Remaining qualification gates before promoting LUMEN into default public LUCID installers:

1. Native Windows and Linux image-generation qualification and Windows owner-private filesystem ACL qualification.
2. Signed public CI installer bundles and clean-machine installation testing across macOS, Windows, and Linux.
3. Distributed `FLUX.3 Klein` PNG reference-image editing, model fragment residency, and abrupt host/daemon termination recovery for upstream `sd-cli`.

For the underlying Phase protocol, receipt cryptography, and workspace crate layout, see [Phase network protocols](protocols.md), [Cryptography, receipts and verification](cryptography-and-receipts.md), and [Workspace architecture, crates and Plasm](architecture-and-crates.md).
