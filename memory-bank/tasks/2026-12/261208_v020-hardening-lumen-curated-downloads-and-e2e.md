# 261208_v020-hardening-lumen-curated-downloads-and-e2e

## Objective
1. Complete dual-validated Phase A1/A2/A4 security & release hardening for LUCID `v0.2.0` (following `v0.2.0-rc46`).
2. Deploy and verify `8757081` live across all three real GPU machines (Mac M5 Max, Mac M1 Max, Ubuntu Desktop RTX 5060 Ti).
3. Polish Desktop Apple HIG Settings, menubar popover navigation, and LUMEN image model workflows.
4. Build verified one-click curated LUMEN image model downloads (`FLUX.3 Klein`, `Qwen Image 2.1 Turbo`, `Stable Diffusion 1.5`) and unify the `Models` modal (`Text | Images`).
5. Execute live end-to-end jobs across every LUCID workload type and save outputs for visual & receipt verification.
6. Record the approved 3-Wave Public Access & Open Compute Network Plan in the Memory Bank.

## Commits Landed on `main` (Post-`v0.2.0-rc46`)
- `c998833` — `security(lucid): harden Phase A1 client-frozen defaults and Phase A2 trust boundaries`
- `8757081` — `Harden v0.2.0 relay capacity, release gates, and audit security fixes` (26 files changed, +1822 / -177; dual-validated to unanimous `PASS` by Codex GPT-6.2-Astra and Claude Opus 5.5)
- `1c817ca` — `fix(desktop): polish settings auto-save, popover navigation, and LUMEN import` (5 files changed, +202 / -101)
- `8748f16` — `feat(lumen): add verified one-click image model downloads and unify Models modal` (6 files changed, +1556 / -231)

## Key Changes Implemented

### 1. Phase A Security & Release Hardening (`c998833`, `8757081`)
- **macOS & Cross-Platform Updater / Sidecar Integrity:** Fixed leading `=` in `codesign -R` requirements across `crates/lucidd/src/updater.rs`, `apps/lucid-desktop/src-tauri/src/lib.rs` (`SIDECAR_TEAM_REQ`), and `scripts/install-lucid.sh`; added Mach-O `codesign --display --verbose=2` verification and pre-canonicalize sidecar symlink rejection; switched default channel to `/releases/latest` with hyphenated prerelease rejection; enforced absolute `powershell.exe` and optional `LUCID_EXPECTED_PUBLISHER` on Windows.
- **Trust Boundaries, Consent & Atomicity:** Wired live `auto_providing_config` fail-closed inbound relay gating (`crates/lucidd/src/router/mod.rs`), persisted `dht_allowed_models` + permanent `lock_dht_publish_disabled()` for `ConsumeOnly`/Tor Join-Only (`registry/mod.rs`, `main.rs`), anchored `/api/lucid/pull` to Trusted Circle + self, made `POST /api/lucid/peers/revoke` fail closed with HTTP 500 on persist errors, serialized compound `node.toml`/`policy.toml` mutations via `NodeConfigStore::lock_mutations()` with symmetric rollback and lock release before slow GGUF hot-import (`node_config.rs`, `ollama/mod.rs`), and fixed popover sharing toggle `manual_pause` handling.
- **Shard Cache Isolation & Runtime Hygiene:** Dropped `ggml-rpc-server -c` and FNV hardlinks, migrated shard hydration to isolated `slice-cache-v2` with RAII `TempFileGuard` + startup-only `.tmp` sweep, removed `LLAMA_CACHE` export, disabled Unix core dumps (`RLIMIT_CORE = 0`), scoped LUMEN scratch directories per node identity with non-symlink startup sweep.
- **Release & License Hygiene:** Bundled `LICENSE-AGPL-3.0` + `LICENSE-APACHE-2.0` in `tauri.conf.json`, added `apps/lucid-desktop/src-tauri` to `cargo audit` in `.github/workflows/security.yml`, hardened `.github/workflows/release.yml` (draft-until-signed), `scripts/sign-macos-release.sh`, `scripts/setup-cloud-relay.sh`, `scripts/phase-validate.sh`, `ChatPanel.svelte`, and `chatClient.ts` (`mergeTurnEvidence`).

### 2. Desktop UX Polish (`1c817ca`)
- Reset `.settings-body.scrollTop = 0` on Settings open and tab switch (`apps/lucid-desktop/src/App.svelte`).
- Auto-saved Memory & Disk sliders on release (`onchange`) via targeted `updateSettings` calls and hid the redundant `"Save Changes"` button in embedded Settings mode (`apps/lucid-desktop/src/lib/OnboardingSheet.svelte`).
- Added `flex-shrink: 0` on `.actions` and `white-space: nowrap` on `.actions button` so `"Check Now"` never wraps.
- Wired the menubar popover gear item (`apps/lucid-desktop/src/lib/PopoverWindow.svelte`) to `open_settings` (`Settings…`) and dismissed competing modals on `lucid-popover-action`.
- Made `ModelImportIntent.alias` optional in `apps/lucid-desktop/src-tauri/src/lumen.rs` with automatic filename-derived alias sanitization.

### 3. Curated One-Click LUMEN Image Downloads & Unified Models Modal (`8748f16`)
- Added compile-time pinned, ungated HuggingFace catalog in `crates/lucidd/src/image_engine.rs` with exact byte sizes and LFS SHA-256 digests verified against HuggingFace's API:
  - **FLUX.3 Klein** (`6.35 GiB` — `flux-3-image-klein-UD-Q4_K_XL.gguf`, `Qwen3-VL-4B-Instruct-UD-Q4_K_XL.gguf`, `flux2-vae.safetensors`)
  - **Qwen Image 2.1 Turbo** (`9.34 GiB` — `qwen-image-2.1-turbo-Q4_K_M.gguf`, `Qwen3-VL-8B-Instruct-UD-Q4_K_XL.gguf`, `qwen_image_2.1_vae_bf16.safetensors`)
  - **Stable Diffusion 1.5** (`3.97 GiB` — `v1-5-pruned-emaonly.safetensors`)
- Added `ConfigUpdate::DownloadCurated` & `ConfigUpdate::CancelDownload` with HTTPS origin/redirect allowlist (`huggingface.co`, `*.huggingface.co`, `*.hf.co`), Tor fail-closed, atomic `.tmp` staging + RAII cleanup + startup orphan sweep, SHA-256 + GGUF v2/v3 / SafeTensors header verification, live progress reporting, auto-install of managed `sd-cli` if unconfigured, and managed-file cleanup on `Remove`.
- Wired `lumen_download_model` and `lumen_cancel_download` IPC in `lumen.rs` & `lib.rs`, unified the `Models` modal header (`Text | Images`) with live progress bars in `App.svelte`, updated `Settings → Images` (`LumenControls.svelte`) to show green `Verified` for installed runtime, unlocked `Allow Chat to Generate Images`, and linked to `Models → Images`.

## Verification & Live End-to-End Evidence

### Automated QA
- `8757081` (Full hardening): `phase-net` 68/68, `lucidd` 696/696, `lucid-desktop` Rust 88/88, `svelte-check` 0/0, Desktop `npm test` 38/38, `vite build`, `rustfmt`, `bash -n`, YAML clean; unanimous `PASS` from Codex GPT-6.2-Astra and Claude Opus 5.5.
- `8748f16` (Curated LUMEN + Unified Models): `lucidd` `image_engine` 16/16 (including 3 new tests for catalog pin/origin invariants, GGUF header validation, and download permission gating), `lucid-desktop` Rust 88/88, `svelte-check` 0/0, Desktop `npm test` 38/38, `vite build`, `rustfmt` clean; Developer ID signed (`7JQGQ7CRH8`) and verified via `codesign --verify --deep --strict -R`.

### Live 3-Machine Physical Verification (`8757081`)
- Deployed across Mac M5 Max (Metal), Mac M1 Max (Metal), and Ubuntu Desktop (RTX 5060 Ti 16 GB CUDA); verified zero `-c` flag on `ggml-rpc-server`, `LLAMA_CACHE` absent on Linux, `Max core file size = 0` on Linux, `slice-cache-v2` active, and live Developer ID sidecar verification on macOS.
- Executed cross-OS 3-machine chain (`Mac M5 Max → /phase/job-relay → Ubuntu Desktop CUDA ↔ /phase/shard-rpc/2.0.0 ↔ Mac M1 Max Metal`): `qwen3.8-iq3xxs:latest` `18.4 tok/s` (`X-Lucid-Receipt-Verified: true`); `gemma-4-12b-it-qat-q4_0` cold `18.69s` / warm `0.29s` (`23.9 tok/s`); `qwen3.6-35b-a3b-q4_k_m` (`7.8 tok/s`) and `gemma-4-26b-a4b-it-q4_k_m` (`15.7 tok/s`), totaling **`433` `slice-cache-v2` wire-dedup hits saving `16.0 GiB`**.

### Live 9-Job All-Workload Verification (`8748f16`)
All 9 live jobs executed against the signed running `LUCID.app` / `lucidd` daemon on Apple Silicon with Trusted Circle peers online:
1. Peer-relayed text (`qwen3.8-iq3xxs:latest`): `HTTP 200`, `X-Lucid-Receipt-Verified: true`, `18.75s`.
2. Sharded cluster text (`gemma-4-12b-it-qat-q4_0`): `HTTP 200`, `8.94s`.
3. Local-only fail-closed guard (`X-Lucid-Local-Only: true` on sharded model): `HTTP 503` in `0.00s` as designed.
4. Sharded 35B MoE text (`qwen3.6-35b-a3b-q4_k_m`): `HTTP 200`, `25.75s`.
5. LUMEN SD 1.5 (`sd15`, verified HF download `4.27 GB` in `38.1s`): `512×512` verified PNG (`618 KB`) in `14.66s`.
6. LUMEN FLUX.3 Klein (`flux3-klein`, verified 3-file HF download `6.81 GB` in `60.1s`): `1024×1024` verified PNG (`1.98 MB`) in `83.39s`.
7. LUMEN FLUX.3 Klein reference edit (`img2img` using `#6`): `1024×1024` verified PNG (`2.28 MB`) in `197.04s` (visually confirmed faithful geometry + winter frost transformation).
8. LUMEN Qwen Image 2.1 Turbo (`qwen-image-2.1-turbo`, verified 3-file HF download `10.02 GB` in `92.2s`, 8 steps): `1024×1024` verified PNG (`1.68 MB`) in `61.48s` (visually confirmed sharp `LUCID` typography + node constellation).
9. Multimodal Vision (`gemma-4-12b-it-qat-q4_0` reading generated `#6` PNG): `HTTP 200`, `18.57s` (accurately described the cobalt glass prism, refractions, and dark slate surface).

## Next Plan Reference
See [public-access-and-open-network-plan.md](../../plans/public-access-and-open-network-plan.md) for the 3-Wave roadmap (Wave 1: Curated Starter Text/Vision Models + Relay B → `v0.2.0`; Wave 2: Open Public Compute Network B1–B4 → `v0.3.0`; Wave 3: Instant Web Chat Gateway).
