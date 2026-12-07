# 261206_four-lane-context-lumen-plasm-boot

## Objective
Execute all four post-`df9df51` priority tracks in parallel isolated worktrees with independent security/reality-check review (`wd25r`, Codex) and live physical two-Mac local-circle verification:
1. **Desktop Chat Context Management + Configurable Reply Length** (`feat/chat-context-management`, `51dad7d`; Agent Room `349997ee-8a80-4c12-a342-902319b01c2b` & `00f99e14-5525-4d9f-b8e3-0650a610a30f`).
2. **LUMEN Compile-Time SHA-256-Pinned Managed `sd-cli` Runtime & Lifecycle Hardening** (`feat/lumen-signed-runtime`, `2b44513`).
3. **PLASM Default-Deny Trusted Circle Remote WASM Execution** (`feat/plasm-trusted-circle`, `57fa0c4`).
4. **Phase Boot Step 1 Renewal Baseline & Compute Daemon Consolidation Inventories** (`feat/boot-renewal-baseline`, `6f2adc4`; Agent Room `70b77408-1413-4bf7-8025-ad62f490bea2` & `555a3fa2-f2f5-47aa-b8b3-26c72b64e896`).

## Outcome
- **Merged into `main` at `79af763`** (`51 files changed, 10,699 insertions(+), 401 deletions(-)`, zero merge conflicts across all four lanes).
- **Independent Security & Reality-Check Review (`wd25r`):** **4/4 `PASS — MERGE`** (0 CRITICAL, 0 HIGH, 0 MEDIUM unresolved).
  - Closed `CHAT-H01` (compacted summary kept in untrusted history, never `system` role), `CHAT-H02` (8192 remote peer output ceiling on OpenAI endpoint and inbound remote admission), `CHAT-M01` (hard stop on `fits === false`), `CHAT-M02` (wire output limit capped to remaining window capacity).
  - Closed `LUMEN-H01` (Windows managed runtime withheld fail-closed pending ACL qualification), `LUMEN-H02` (pre-spawn full distribution verification), `LUMEN-M01` (Auto-route local fallback when Cluster enabled), `LUMEN-M02` (Unix dir `sync_all()`), `LUMEN-M03` (helper GPU lease retained until reap succeeds), `LUMEN-L01` (provisioning text).
  - Closed `PLASM-H01` (Windows remote WASM sharing withheld fail-closed pending ACL qualification), `PLASM-M01` (revocation-aware `select!` on pending output publication), `PLASM-M02` (`privacy_mode_detected()` inside `CircleWasmServer::install()` + fail-closed on empty/unidentified Linux `os-release`).
  - Closed `BOOT-H01` (static Linux ELF + target `ARCH` validation before initramfs helper copy), `BOOT-M01..M04`, `BOOT-L01`.
- **Combined Integration QA (post-merge):**
  - `cargo fmt --all -- --check`: PASS
  - `cargo clippy --workspace --all-targets -- -D warnings` + Desktop `clippy --all-targets -- -D warnings`: PASS
  - Rust workspace + Desktop tests: **1,137 passed, 0 failed, 9 pre-existing ignored**
  - Frontend (`apps/lucid-desktop`): `npm test` **38/38 passed**, `svelte-check` **0 errors, 0 warnings**, `vite build` PASS
  - `python3 scripts/check-managed-runtimes.py --verify-local`: PASS (6 Node.js `v24.23.0` + 3 LUMEN `sd-cli` distributions; 3/3 archives and 70/70 member SHA-256 digests independently re-verified)
  - Boot scripts: 6/6 `shellcheck -S error` PASS, `cargo test -p plasm --locked` 132/132 PASS, PHP compat 4/4 PASS
- **Live Physical Two-Host Trusted Circle PLASM Verification (`scripts/plasm-circle-two-host.sh --remote <second-mac>`, port `47101`):** **7/7 PASS, 0 failed**:
  1. `default deny` (refused while `sharing_enabled=false`)
  2. `opt-in verified receipt + commitment parity` (Ed25519 `verify_strict` + identical SHA-256 commitment)
  3. `unapproved module refused`
  4. `mid-run revocation (0s)` (live `circle share off` aborted spinning guest cleanly)
  5. `re-enable recovery`
  6. `requester cancel` (verified `Cancelled` receipt)
  7. `per-peer revoke refused`
  Provider telemetry confirmed strictly metadata-only (zero stdin/stdout, PeerIds, or IPs logged).

## Honest Remaining Release Gates
- Native Windows & Linux LUMEN image-generation qualification and Windows owner-private ACL qualification for managed LUMEN / remote PLASM remain open.
- Public signed CI release bundles (`v0.2.0-rc43+`), clean-machine installer verification, and abrupt host/daemon termination recovery for upstream `sd-cli` remain open.
- Phase Boot Step 2 Linux container image rebuild, hardware matrix qualification, and Private-mode/netboot verification fixes documented in `memory-bank/releases/boot/renewal-inventory.md` remain open.

## Artifacts & References
- Merge commit on `main`: `79af763`
- Boot & consolidation inventories: `memory-bank/releases/boot/renewal-inventory.md`, `memory-bank/releases/boot/daemon-consolidation-inventory.md`
- Managed runtimes runbook: `docs/managed-runtimes.md`
- Agent Room evidence IDs: `3cdcb062-008a-40ec-b911-a13976449d93`, `d0738076-3dc9-4e43-bee9-9aec7ea7d1ae`, `5ebb8570-1d00-49d8-b6e1-61b30da1380d`, `bfa1d909-0252-464c-9454-96ac7aca8a97`
