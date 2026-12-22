# 261221_discover-for-me-engines-models

## Objective

Add opt-in, strictly read-only **"Discover for me"** discovery of installed local inference engines and compatible local GGUF model files (`auto_discover_local_models: bool`, default `false`) across `lucidd` and LUCID Desktop, keeping conservative default scanning unchanged until the user clicks **Discover for me** or enables the setting.

## Outcome

- **Commit:** `34ce844` (fast-forward merged into `main`, **0 new files**, **0 new crates / 0-byte `Cargo.lock` diff**)
- **QA Verified:**
  - `cargo fmt --check` (workspace + Desktop `src-tauri`): ✅ PASS
  - `cargo clippy --locked -p lucidd --all-targets -- -D warnings`: ✅ PASS (0 warnings)
  - `cargo test --locked -p lucidd --lib -- --test-threads=4`: ✅ PASS (`837/837`, `+7` new tests)
  - Desktop `src-tauri` `cargo clippy --locked --all-targets -- -D warnings` + `cargo test --locked`: ✅ PASS (`221/221`, 0 warnings)
  - Desktop frontend `npm test` + `npm run check` (`svelte-check`): ✅ PASS (`262/262`, `+3` new tests, `0` errors / `0` warnings)

## Files Modified

- `crates/lucidd/src/node_config.rs` — Added `#[serde(default)] pub auto_discover_local_models: bool` (defaults `false`) + persistence round-trip unit test.
- `crates/lucidd/src/runtime_manager.rs` — Added `DetectedInferenceEngine` and additive `ExistingInferenceStatus` fields (`lmstudio_running`, `auto_discover_enabled`, `detected_engines`); raised `MAX_DISCOVERED_MODELS` `64 → 128`; respected `OLLAMA_MODELS` env var; extended read-only `detect_existing_llama_server` and `infer_quantization_from_name` (`MXFP4`, `MXFP4_MOE`, `Q4_K_XL`, `IQ4_NL`, `IQ3_XXS`, `IQ2_XXS`, `Q4_1`, `BF16` before `F16`, etc.); added opt-in scanners behind `auto_discover_local_models` (LM Studio loopback status + `settings.json` custom `modelsDirectory` validated via `validate_model_dir`, HuggingFace Hub `models--*/snapshots/*` with strict intra-repo symlink containment + snapshot dedup + symlinked sibling `mmproj`, `llama.cpp` cache, Jan, GPT4All, depth-1-only `~/Downloads`, canonical cross-store deduplication, and read-only engine detection including Apple Silicon `mlx_lm.server`) + 5 unit tests.
- `crates/lucidd/src/ollama/mod.rs` — Exposed `auto_discover_local_models` in `GET /api/lucid/status`, wired `POST /api/lucid/settings` with policy-failure rollback and immediate `cached_probe` invalidation.
- `crates/lucidd/src/ollama/tests.rs` — Added control API test verifying default `false`, toggle `true`/`false`, cache invalidation, and `/api/lucid/probe` reflection.
- `apps/lucid-desktop/src-tauri/src/lib.rs` — Added `#[serde(default, skip_serializing_if = "Option::is_none")] auto_discover_local_models: Option<bool>` to `SettingsPatch` + serialization test.
- `apps/lucid-desktop/src/lib/api.ts` — Added `DetectedInferenceEngine`, backward-compatible `DaemonStatus` / `ExistingInferenceStatus` fields, `autoDiscoverActive()`, and `summarizeDetectedEngines()`.
- `apps/lucid-desktop/src/lib/format.ts` — Added `sourceLabel()` mappings for `huggingface`, `llama.cpp`, `jan`, `gpt4all`, `downloads`, and `public_pool`.
- `apps/lucid-desktop/src/App.svelte` — Added **Discover for me** action button in Models → Text header and empty state, compact **Engines** summary strip in Models sidebar, and **Auto-discover local inference engines & models** toggle in Settings → General.
- `apps/lucid-desktop/tests/runtimeUpdate.test.ts` — Added unit tests for `sourceLabel()`, `autoDiscoverActive()`, and `summarizeDetectedEngines()`.

## Security & Consent Boundaries

- Default remains conservative (`auto_discover_local_models: false`) until explicitly opted in.
- Strictly read-only: no unpinned binaries are ever executed, and no discovered model is provided or shared until the operator clicks **Provide…**.
- HuggingFace Hub symlink resolution verifies `canonical_target.starts_with(&canonical_repo_root)` to reject escaping symlinks; LM Studio `settings.json` rejects symlinks and validates custom directories with `validate_model_dir()`; `~/Downloads` is strictly depth-1 only.
