# Compute Daemon Consolidation Inventory (`lumend` and `plasmd`)

**Date:** 2026-12-06
**Baseline Commit:** `e1f30c0` (`main`)
**Branch:** `feat/boot-renewal-baseline`
**Related ADR:** [Safe, open, global compute and Phase Boot renewal](../../decisions.md#2026-12-06-safe-open-global-compute-and-phase-boot-renewal)
**Related Inventory:** [Phase Boot Renewal Inventory and Clean VM Baseline](./renewal-inventory.md)

---

## 1. Purpose and Non-Regression Rules

Per the accepted 2026-12-06 architecture direction (`memory-bank/decisions.md:1254-1258`), Phase is converging on `lucidd` as the primary headless-capable managed compute engine for text, images (LUMEN), and WASM (PLASM), while preserving reusable libraries, Phase Boot artifact/provider contracts, and PHP SDK compatibility.

This inventory provides an exact `file:line` audit of every standalone `lumend` and `plasmd` entry point, Boot provider adapter, systemd/initramfs caller, and PHP SDK caller, followed by a parity-gate migration checklist.

**Non-negotiable guardrails enforced during inventory and future migration:**
- **No deletion** of legacy `lumend`, `plasmd`, `phase-discover`, `phase-verify`, or `phase-fetch` entry points until every applicable parity gate passes and a compatibility migration window is complete.
- **No renaming** of `lucidd`, `plasmd`, or `lumend` during the current LUCID release track.
- **No permission expansion:** default-deny remote admission, explicit operator allowlists, loopback-only management APIs, and strict Ed25519 verification remain invariants.
- **No breaking changes** to `phase-discover`, `phase-verify`, `phase-fetch`, `ProviderServer`, `BootManifest` wire format, or `php-sdk`.

---

## 2. Standalone `lumend` CLI and Library Inventory

**Crate:** `crates/lumend/Cargo.toml:1-25` (`publish = false`, `#![deny(unsafe_code)]`)
**Library export:** `crates/lumend/src/lib.rs:3` (`pub mod worker`) — already embedded directly by `lucidd` at `crates/lucidd/src/image_engine.rs:16` (`crates/lucidd/Cargo.toml:28`).

### 2.1 `lumend` Subcommands (`crates/lumend/src/main.rs:134-172,478-519`)

| Command | Definition & Handler (`file:line`) | Role / Behavior | Security & Isolation Boundary | Current Callers | Current `lucidd` Coverage | Consolidation Disposition |
|---|---|---|---|---|---|---|
| `lumend devices` | `crates/lumend/src/main.rs:137,202-219,481` | Verifies pinned `sd-cli` SHA-256 and runs `sd-cli --list-devices` (120 s timeout) against local or `--rpc` loopback endpoints. | Requires `--runtime` + `--runtime-sha256`; rejects non-loopback `--rpc` (`main.rs:707-722`). | `crates/lumend/lab/smoke.py:115`, `crates/lumend/README.md:45`. | Partial: `lucidd` probes devices internally via `image_engine`, not via a standalone subcommand. | **Retain as lab/diagnostic CLI** until `lucidd` exposes equivalent device-probe diagnostics or lab harness migrates. |
| `lumend generate` | `crates/lumend/src/main.rs:78-132,139,221-434,482` | Signs `JobSpec::ImageGen` manifest (`Sd15`, `Flux3Klein`, `QwenImage21Turbo`), verifies model/component/reference PNG SHA-256, executes `ImageWorker`, saves signed run bundle (`manifest.json`, `receipt.json`, `artifact.json`, `image.png`, optional `reference.png`), verifies bundle before returning JSON or `--events` NDJSON; supports `--prompt-file` and `--cancel-on-stdin-eof`. | Private `0700` `--state-dir` (`main.rs:174-200`); refuses symlinked state dirs; verifies model/runtime digests; optional `--diagnostics` conflicts with `--events`. | `crates/lumend/lab/smoke.py`, `crates/lumend/README.md:47-51,89-98`. | **Embedded in `lucidd`:** `ImageEngine` (`crates/lucidd/src/image_engine.rs:1-1009`) exposes `GET /api/lucid/images` and `POST /api/lucid/images/generate` (`crates/lucidd/src/ollama/mod.rs:1292-1295`). | **Keep standalone CLI as diagnostic harness** while `lucidd` owns first-party serving; retire standalone compute-serving role only after Parity Gates G1-G3. |
| `lumend peer-id` | `crates/lumend/src/main.rs:141-144,483-486`; `crates/lumend/src/tunnel.rs:19-24` | Loads/creates `NodeIdentity` in `--state-dir` and prints its derived libp2p `PeerId`. | Private state directory check. | `crates/lumend/lab/smoke.py:45-47`, `crates/lumend/lab/engine_smoke.py:241`, `crates/lumend/README.md:218`. | `lucidd` prints/exposes its own `PeerId`, but `engine_smoke.py:241` uses `lumend peer-id` to pre-compute isolated state-dir PeerIds before launching `lucidd`. | **Retain** until test harnesses use a shared identity utility or `lucidd` subcommand. |
| `lumend rpc-serve` | `crates/lumend/src/main.rs:146-155,487-501`; `crates/lumend/src/tunnel.rs:48-104` | Admits one exact `--allow-peer` over authenticated Phase `ShardRpcHandler` to a loopback `--target` GGML RPC helper (`SLOTS=4`, `IDLE_MS=120_000`, `SESSION_MS=600_000`). | Rejects non-loopback `--target` (`tunnel.rs:54-57`); single exact peer filter; no relay/AutoNAT/DCUtR; prints JSON readiness line. | `crates/lumend/lab/smoke.py:98-106`, `crates/lumend/README.md:220-222`. | `lucidd` manages leased image-cluster RPC helpers inside `crates/lucidd/src/image_engine.rs` (`ClusterContext`), not standalone manual tunnel CLI. | **Retain as lab RPC harness**; do not expose as public service; evaluate retirement only after cross-host `lucidd` cluster qualification. |
| `lumend rpc-forward` | `crates/lumend/src/main.rs:157-164,502-506`; `crates/lumend/src/tunnel.rs:106-164` | Dials an explicit remote `/p2p/<PeerId>` multiaddr and exposes an authenticated Phase RPC tunnel on local `127.0.0.1:<port>`. | Outbound-only libp2p discovery; loopback listener only. | `crates/lumend/lab/smoke.py:108-112`, `crates/lumend/README.md:223-224`. | Same as `rpc-serve`. | **Retain as lab RPC harness** alongside `rpc-serve`. |
| `lumend verify` | `crates/lumend/src/main.rs:166-171,436-476,507-517` | Offline verification of a saved run bundle (`manifest.json`, `receipt.json`, `artifact.json`, `image.png`, optional `reference.png`) against local `identity.key`. | Checks Ed25519 manifest & receipt signatures, signer match, job hash binding, PNG decode & commitment accumulator. | `crates/lumend/lab/smoke.py`, `crates/lumend/README.md:54`. | No standalone `lucidd verify` CLI equivalent yet. | **Retain**; preserve offline verification capability in any future consolidated CLI. |

---

## 3. Standalone `plasmd` CLI, Helpers, and Library Inventory

**Crate:** `crates/plasm/Cargo.toml:1-100` (`license = "Apache-2.0"`, `#![deny(unsafe_code)]`)
**Library export:** `crates/plasm/src/lib.rs:38-60` — already embedded by `lucidd` at `crates/lucidd/src/wasm_engine.rs:44-47` (`PlasmConfig`, `WasmtimeWorker`, `WorkerSecurityConfig`, `WasmReceiptVerifier`).

### 3.1 `plasmd` Subcommands (`crates/plasm/src/main.rs:40-163,406-865`)

| Command | Definition & Handler (`file:line`) | Role / Behavior | Security & Isolation Boundary | Current Callers | Current `lucidd` Coverage | Consolidation Disposition |
|---|---|---|---|---|---|---|
| `plasmd init` | `crates/plasm/src/main.rs:42-46,407-426` | Writes default `Config` JSON atomically (`0600`) to `--path` or `~/.config/plasm/config.json`. | Atomic `0600` staged write (`crates/plasm/src/config.rs:80-139,439-462`); `provide_wasm_enabled: false`. | Operator setup / docs. | `lucidd` reads `PlasmConfig` via `--wasm-config` (`crates/lucidd/src/main.rs:482-491,2544-2569`), does not generate it. | **Retain** during migration; provide equivalent config bootstrap if `plasmd` compute CLI is later retired. |
| `plasmd start` | `crates/plasm/src/main.rs:48-63,427-513` | Loads `Config` (`--config`, `~/.config/plasm/config.json`, `/etc/plasm/config.json`, or default), loads/creates persistent `NodeIdentity`, runs libp2p `Discovery` event loop, dials `--peer`. | **Discovery-only:** explicitly sets `supported_kinds: Vec::new()` (`main.rs:470-473`) and registers no execution handler; never serves remote WASM jobs. | `boot/rootfs/etc/systemd/system/plasmd.service:9`, `crates/plasm/systemd/plasmd.service:9`, `boot/initramfs/scripts/plasm-init.sh:124,126`, `boot/examples/hello-job.sh:43`. | `lucidd` runs full managed discovery + routing + optional local workers. | **Legacy candidate for deprecation** ONLY after Boot systemd/initramfs units migrate to `lucidd` (Step 3) and Debian packaging updates. |
| `plasmd run` | `crates/plasm/src/main.rs:68-79,514-550` | Executes a local `.wasm` file via `Wasm3Runtime::execute_bounded` (300 s timeout, bounded `MAX_WASM_BYTES`/`MAX_INPUT_BYTES`, 5 s stdin EOF deadline). `--quiet` suppresses stderr tracing. | Local CLI only; interactive TTY stdin treated as empty (`main.rs:202-208`). No receipt emitted. | **PROTECTED CALLER:** `php-sdk/src/Transport/LocalTransport.php:34` (`plasmd run --quiet <wasmPath> 2>&1`), `examples/local_test.php:22-28`, `boot/examples/hello-job.sh:101`. | `lucidd` exposes `POST /api/lucid/wasm/execute` by pre-approved CID only (not arbitrary local file path); not a drop-in CLI substitute for `LocalTransport.php`. | **PROTECT — DO NOT BREAK OR REMOVE.** Keep `plasmd run --quiet` working until PHP SDK migrates to a documented replacement transport. |
| `plasmd execute-job` | `crates/plasm/src/main.rs:81-88,562-617` | Legacy M3 local job execution via `ExecutionHandler` with ephemeral `SigningKey`; prints JSON `{ job_id, exit_code, stdout, stderr, receipt }`. | Local-only CLI; `crates/plasm/src/network/execution.rs:4` notes no module approval gate (must never be exposed over network). | `boot/examples/hello-job.sh:95,120`, unit parser test `crates/plasm/src/main.rs:960`. | Superseded functionally by `plasmd compute` and `lucidd` `WasmEngine`. | **Legacy candidate for deprecation** after `boot/examples/hello-job.sh` migrates to `plasmd compute` or `lucidd`. |
| `plasmd compute` | `crates/plasm/src/main.rs:94-105,319-389,551-561` | Imports one local `.wasm` into an existing `--artifacts` `ArtifactStore` (refusing symlinks), signs `JobSpec::Wasm` with `--identity` or ephemeral key, runs `WasmtimeWorker` restricted to that exact CID + signer, verifies `SignedReceipt<JobResult>` + `CommitmentAccumulator`, prints JSON report. | Strict local-only security boundary (`main.rs:211-389`); bounded stdin/output; zero network access. | Operator / verification tests (`crates/plasm/src/main.rs:924-1146`). | **Embedded in `lucidd`:** `WasmEngine` (`crates/lucidd/src/wasm_engine.rs:1-1069`) exposes `GET /api/lucid/wasm` and `POST /api/lucid/wasm/execute` (`crates/lucidd/src/ollama/mod.rs:1296-1298`) when `--wasm-config` + `--wasm-artifacts` are configured (disabled under `--tor-socks5` and `infrastructure` mode, `crates/lucidd/src/main.rs:764-805`). | **Retain as local verification CLI** until a consolidated CLI or parity gate explicitly replaces one-shot local signed WASM execution. |
| `plasmd serve` | `crates/plasm/src/main.rs:107-135,618-721` | Starts Phase Boot HTTP artifact provider (`ProviderServer::new(config).run().await`) on `--bind`/`--port` serving `--artifacts` for `--channel`/`--arch`. | Binds `0.0.0.0:8080` by default; note `--no-dht` and `--no-mdns` currently affect only the startup banner (HTTP-only server). | Phase Boot netboot workflow (`memory-bank/progress.md:558,576`), `plasmd provider` error hints (`main.rs:797,851`). | **Not in `lucidd`.** Boot artifact serving is a distinct Phase Boot product responsibility (`decisions.md:1255`). | **PROTECT — RETAIN FOR PHASE BOOT.** Do not delete or merge into `lucidd`'s compute-serving retirement scope. |
| `plasmd provider status` | `crates/plasm/src/main.rs:148-156,724-803` | HTTP GET `<addr>/status`; prints human-readable or `--json` provider health/metrics. | Read-only HTTP client (default `http://localhost:8080`). | Boot provider operators. | **Not in `lucidd`.** | **PROTECT — RETAIN WITH `plasmd serve`.** |
| `plasmd provider list` | `crates/plasm/src/main.rs:158-162,804-857` | HTTP GET `<addr>/manifest.json`; lists `channel`, `arch`, and `artifacts[*].{size_bytes, hash, download_url}`. | Read-only HTTP client; depends directly on `BootManifest` JSON shape. | Boot provider operators. | **Not in `lucidd`.** | **PROTECT — RETAIN WITH `plasmd serve`.** |
| `plasmd version` | `crates/plasm/src/main.rs:142,860-864` | Prints `plasmd version <CARGO_PKG_VERSION>`. | Read-only. | Diagnostics / packaging checks. | N/A | **Retain** while `plasmd` binary exists. |

### 3.2 Companion Boot Helper Binaries (`crates/plasm/Cargo.toml:20-30`)

| Binary | Source (`file:line`) | Contract & Callers | Consolidation Disposition |
|---|---|---|---|
| `phase-discover` | `crates/plasm/src/bin/phase_discover.rs:1-282` | Called by `boot/initramfs/init:290-305`, `boot/initramfs/scripts/mode-handler.sh:105-118,269-282`; built and static-ELF-verified by `boot/Makefile:299-372`. | **PROTECT — PHASE BOOT CORE.** Must not be broken by compute daemon consolidation. |
| `phase-verify` | `crates/plasm/src/bin/phase_verify.rs:1-343` | Built and static-ELF-verified by `boot/Makefile:299-372`; part of Phase Boot verification trust boundary (`boot/docs/THREAT-MODEL.md:47`). | **PROTECT — PHASE BOOT CORE.** Harden in Boot Renewal Step 2 (strict Ed25519, real root key, `expires_at`). |
| `phase-fetch` | `crates/plasm/src/bin/phase_fetch.rs:1-373` | Built and static-ELF-verified by `boot/Makefile:299-372`; part of Phase Boot fetch pipeline (`boot/docs/THREAT-MODEL.md:48`). | **PROTECT — PHASE BOOT CORE.** Reconcile hash-prefix contract in Boot Renewal Step 2. |

---

## 4. Protected Integration Contracts (`file:line` Audit)

### 4.1 Boot Provider Adapter (`crates/plasm/src/provider/server_adapter.rs`)

- **Adapter wiring (`crates/plasm/src/provider/server_adapter.rs:25-87`):** `ProviderServer` wraps `phase_artifact_server::ArtifactServer`, sets `.with_info_name("plasmd-provider")` (`line 54`), `.with_info_version(env!("CARGO_PKG_VERSION"))` (`line 55`), and installs `BootManifestProvider` (`lines 47-56,71-87`), which delegates to `ManifestGenerator::new(store, None)` (`line 48`) -> `generate_signed(channel, arch)` (`line 80`).
- **Re-exported public API (`crates/plasm/src/provider/mod.rs:14-49`):** Preserves `plasm::provider::{ArtifactInfo, BootManifest, ManifestBuilder, ProviderInfo, Signature, ProviderConfig, ProviderServer, ManifestGenerator, ArtifactServer, ArtifactStore, BlobId, ...}`.
- **HTTP wire routes (`crates/phase-artifact-server/src/server.rs:8-22`):**
  - `GET /` (server info JSON)
  - `GET /health` (200 / 503 health probe)
  - `GET /status` (health + metrics JSON; consumed by `plasmd provider status`)
  - `GET /manifest.json` and `GET /:channel/:arch/manifest.json` (`BootManifest` JSON; consumed by `boot/initramfs/init:336-346` and `plasmd provider list`)
  - `GET /:channel/:arch/:artifact` (HTTP 206 `Range:` streaming + `X-Artifact-Hash`; regression-tested in `crates/plasm/tests/boundary_artifact_server.rs:21-124`)
  - `GET /blobs/:prefix/:filename` (content-addressed blob store)
- **Boundary regression tests (must stay green):**
  - `crates/plasm/tests/boundary_artifact_server.rs:20-124` (`artifact_server_e2e_range`)
  - `crates/plasm/tests/boundary_manifest_pipeline.rs:28-138` (`manifest_sign_serialize_fetch_verify`)

### 4.2 Systemd and Initramfs Callers

| Caller (`file:line`) | Exact Invocation / Contract | Observed Drift / Constraints |
|---|---|---|
| `boot/rootfs/etc/systemd/system/plasmd.service:9` | `ExecStart=/usr/bin/plasmd start --config /etc/plasm/config.json` | Hardened unit (`ProtectSystem=strict`, `ProtectHome=true`, `ReadWritePaths=/var/lib/plasm`, `MemoryMax=512M`, `CPUQuota=50%`). Note `plasmd start` calls `default_identity_path()` (`crates/plasm/src/main.rs:458-459`), which resolves via `dirs::config_dir()` (`crates/phase-identity/src/default_path.rs:29-31`) to `$XDG_CONFIG_HOME/phase/identity.key` (defaulting to `~/.config/phase/identity.key` on Linux). Under `ProtectHome=true`, this fails unless `XDG_CONFIG_HOME`/`HOME` is directed inside `/var/lib/plasm`; an explicit identity-path CLI/env override does not currently exist and is proposed work for Step 3. |
| `crates/plasm/systemd/plasmd.service:9` | `ExecStart=/usr/bin/plasmd start` | Packaged via `[package.metadata.deb]` (`crates/plasm/Cargo.toml:94-100`). Uses default config search path (`~/.config/plasm/config.json` -> `/etc/plasm/config.json`). |
| `boot/initramfs/scripts/plasm-init.sh:29-42,60,123-127` | Searches `/bin/plasmd`, `/usr/bin/plasmd`, `/usr/local/bin/plasmd`; invokes `"$plasmd_bin" start --config /etc/plasm/config.json` (or `start` without config); probes `http://localhost:4001/health` if `curl` is installed. | Port 4001 is libp2p TCP, not HTTP; readiness check only succeeds without `curl` via `pgrep -x plasmd` (`lines 64-71`). |
| `boot/rootfs/etc/plasm/config.json:1-13` | Legacy JSON fields (`listen_addrs`, `peer_addrs`, `bootstrap_peers`, `max_concurrent_jobs: 2`, `limits: {64 MiB, 1 core, 180s}`). | Valid under `crates/plasm/src/config.rs:142-295`; keeps `provide_wasm_enabled: false`. |
| `boot/examples/hello-job.sh:32,43,95,101,120` | Checks `pgrep -x plasmd`; invokes `plasmd execute-job` (if in `--help`) else `plasmd run`. | Demo script only; relies on legacy CLI surface. |

### 4.3 PHP SDK Callers

| Caller (`file:line`) | Exact Contract | Regression Evidence |
|---|---|---|
| `php-sdk/src/Transport/LocalTransport.php:14-79` | Shells out to `escapeshellarg($this->plasmdPath) . ' run --quiet ' . escapeshellarg($wasmPath) . ' 2>&1'` (`line 34`); pipes optional `$input` to stdin (`lines 50-53`), reads stdout/stderr, parses WASM stdout via `extractWasmOutput()` (`lines 89-121`), wraps exit code and wall time in `Receipt::createMock` (`lines 68-72`). | Requires `plasmd run --quiet <wasmPath>` to accept stdin and print raw guest stdout without tracing noise. |
| `php-sdk/src/Client.php:21-35` | Default `'plasmd_path' => 'plasmd'`, `'mode' => 'local'` constructs `LocalTransport`. | Public SDK constructor option `plasmd_path`. |
| `examples/local_test.php:22-29` | Resolves `target/release/plasmd` (fallback `target/release/plasm`) and passes as `plasmd_path`. | Depends on `plasmd` binary name in workspace `target/release/`. |
| `crates/plasm/tests/boundary_php_compat_receipt.rs:20-78` + `examples/php_compat_receipt_check.php:56-108` | Verifies Rust `WasmtimeWorker` `SignedReceipt<JobResult>` canonical-JSON bytes and Ed25519 signature against PHP `Crypto::canonicalJsonEncode` and `Receipt::verify($pubkeyHex)`. | Must remain green across any `plasm` / `lucidd` compute changes. |

---

## 5. Licensing and Redistribution Boundary Note

Per `memory-bank/decisions.md:1255`, preserve existing libraries/licenses and audit licensing implications before redistribution:

| Crate / Directory | Declared License | Notes |
|---|---|---|
| `crates/plasm/` | `Apache-2.0` (`crates/plasm/Cargo.toml:8`, `crates/plasm/src/lib.rs:1`) | Substrate-aligned permissive license; also hosts `phase-discover`, `phase-verify`, `phase-fetch`, and `ProviderServer`. |
| `crates/phase-artifact-server/` | `Apache-2.0` (`crates/phase-artifact-server/src/server.rs:1`) | Shared artifact server and `BlobId` crate. |
| `crates/lucidd/` | `AGPL-3.0-or-later` (`crates/lucidd/src/main.rs:1`, `wasm_engine.rs:1`, `image_engine.rs:1`) | Primary managed compute engine. Linking `Apache-2.0` libraries (`plasm`, `phase-artifact-server`) into an `AGPL-3.0-or-later` binary is standard, whereas pulling `AGPL-3.0-or-later` code back into `Apache-2.0` crates (`plasm`, `boot/` Apache-2.0 docs/helpers) would change their license obligations. |
| `crates/lumend/` | Unspecified (`publish = false`, `crates/lumend/Cargo.toml:6`) | `crates/lumend/README.md:6-7` explicitly notes that a LUMEN product version and application license still require a product decision before public redistribution. |

---

## 6. Parity-Gate Migration Checklist (Before Any Legacy Compute Entry-Point Retirement)

Legacy standalone daemon and local job-execution entry points (`plasmd start` [discovery-only, `crates/plasm/src/main.rs:468-473`], `plasmd execute-job` [local-only M3 CLI, `crates/plasm/src/main.rs:562-617`], and standalone `lumend` compute/lab commands) MUST NOT be deleted or renamed until every applicable gate below is verified and signed off:

### Gate G0 — Protected Surface Isolation (Boot + PHP SDK)
- [ ] Keep `phase-discover`, `phase-verify`, `phase-fetch` intact and building cleanly from `crates/plasm` (verified by `cargo test -p plasm --locked` and `boot/Makefile`).
- [ ] Keep `plasmd serve`, `plasmd provider status`, `plasmd provider list`, and `ProviderServer` wire format intact (`boundary_artifact_server`, `boundary_manifest_pipeline` passing).
- [ ] Keep `plasmd run --quiet <wasm_file>` behavior intact for `php-sdk/src/Transport/LocalTransport.php` until PHP SDK ships and documents a replacement transport (e.g., loopback `lucidd` HTTP transport or explicit versioned CLI shim) with a deprecation notice.
- [ ] Keep Rust-to-PHP `SignedReceipt<JobResult>` canonical-JSON verification green (`boundary_php_compat_receipt` + `examples/php_compat_receipt_check.php`).

### Gate G1 — `lucidd` Headless Compute Parity for LUMEN (`crates/lumend`)
- [ ] Confirm `lucidd` (`crates/lucidd/src/image_engine.rs`) covers all production LUMEN workflows (SD 1.5, Qwen-Image-2.1 Turbo, FLUX.3 Klein, reference-image editing, cancellation, receipt verification, bounded VRAM/queue isolation).
- [ ] Provide a supported diagnostic/device-probe and offline run-bundle verification workflow equivalent to `lumend devices` and `lumend verify` (or formally retain `lumend` as an internal dev/lab binary with `publish = false`).
- [ ] Migrate `crates/lumend/lab/engine_smoke.py:241` off `lumend peer-id` (only if `lumend` binary is ever retired) without weakening isolated multi-node test coverage.
- [ ] Complete cross-physical-host qualification for distributed placement and finalize LUMEN license/version decision (`crates/lumend/README.md:6-7`).

### Gate G2 — `lucidd` Headless Compute Parity for PLASM (`crates/plasm`)
- [ ] Confirm `lucidd`'s `WasmEngine` (`crates/lucidd/src/wasm_engine.rs`) preserves all default-deny invariants: disabled by default, requires private `--wasm-config` (`0600`) + pre-populated `--wasm-artifacts`, disabled under `--tor-socks5` and `infrastructure` mode, no module fetch/upload, no runtime permission edits, independent CPU permit pool, cancellation on drop, and receipt + commitment verification before exposing output.
- [ ] Define and document the supported headless operator path for local signed WASM execution and config initialization (parity with `plasmd init` and `plasmd compute`).
- [ ] Preserve `crates/plasm` library crate (`Apache-2.0`) as the reusable Wasmtime worker and Phase Boot provider crate.

### Gate G3 — Phase Boot Systemd and Initramfs Migration
- [ ] Migrate `boot/rootfs/etc/systemd/system/plasmd.service`, `boot/initramfs/scripts/plasm-init.sh`, and `boot/examples/hello-job.sh` to the qualified headless `lucidd` engine (Boot Renewal Step 3) while fixing the `ProtectHome=true` identity path and port-4001 health-check mismatch.
- [ ] Verify in QEMU x86_64 and ARM64 VMs that booting in Private, Connected, and default-off Contributor policies starts no unintended listeners, no unauthorized remote workers, and zero persistent writes in Private mode.
- [ ] Update `crates/plasm/systemd/plasmd.service` and `[package.metadata.deb]` only after operator migration documentation is published.

### Gate G4 — Deprecation Window and Compatibility Shims
- [ ] Announce deprecation of legacy standalone `plasmd` commands (`plasmd start` [discovery-only] and `plasmd execute-job` [local-only M3 CLI]) with clear replacement commands and a documented compatibility window (no silent breaking removal).
- [ ] Ensure any future CLI wrapper emits explicit stderr migration notices without corrupting stdout JSON or PHP SDK output streams.

### Gate G5 — Security, Privacy, and Licensing Sign-Off
- [ ] Confirm zero permission expansion across all migrated units, configs, and HTTP endpoints (no wildcard submitters, no unauthenticated remote execution, no public WASM dispatch).
- [ ] Complete license compatibility audit across `Apache-2.0` (`plasm`, `phase-artifact-server`), `AGPL-3.0-or-later` (`lucidd`), and `lumend` before redistributing any consolidated Phase Boot or LUCID package.
- [ ] Pass full regression suite: `cargo test -p plasm --locked`, `cargo test -p lumend --locked`, `cargo test -p lucidd --locked`, and `php examples/php_compat_receipt_check.php`.
