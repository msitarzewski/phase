# 261214_phase-boot-2027-wave

## Objective

Complete the four-lane **Phase Boot 2027 Wave** (`wave-phase-boot-2027`, merged on `main` at `993e3d2`) following bare-metal Lenovo UEFI Wi-Fi proof (`2e103e2` → `180b62e`): authenticated DHT discovery & signed UTC time recovery, offline root + delegated release signing with Internet-default USB and mirror hosting, the full portable LUCID Console TUI, verified one-click Desktop USB downloads, reproducible Secure Boot UKI builds, and refreshed architecture/threat-model docs — with **0 new crates** (`Cargo.lock` untouched).

## Outcome

- **Merge Commit:** `993e3d2` (incorporating Lanes A `cce4fae`, B `100c35f`, C `f520fb1`, D `5d7a8ad`, integration `7a41b7b`/`f6fb412`, and dual-audit remediation `870aa57`).
- **Bare-Metal Prerequisite (`180b62e`):** Live-verified UEFI → Realtek `rtw89_8852be` Wi-Fi TUI → DHCP → automatic DHT → Ed25519 + SHA-256 → RAM `kexec` → Debian 13 → `lucidd 0.3.8 ● ONLINE` → Phase Node Console TUI on physical Lenovo hardware with 0 internal disk writes; polished interactive UTC clock recovery, per-attempt `mktemp -d`, `0700` Wi-Fi credential scrub, live `/sys/block/*/stat` counters, and macOS Full Disk Access guidance.
- **Dual Cross-Model Adversarial Audit (Codex ↔ Claude):** 0 CRITICAL findings; all 7 unique HIGH and 5 MEDIUM findings remediated and re-verified in `870aa57`.
- **Automated Verification:**
  - `phase-artifact-server` + `plasm`: **300/300** passed (`--locked`)
  - `phase-net --lib`: **84/84** passed (`--locked`)
  - `lucid-desktop` (`src-tauri`): **220/220** passed (`--locked`)
  - `lucid-desktop` frontend: **251/251** passed (Vitest) · `svelte-check`: `0 errors / 0 warnings`
  - `cargo clippy --locked --all-targets -- -D warnings` & `cargo fmt --check`: clean on workspace + Desktop
  - `boot/tests/smoke-verify.sh`: **22/22 PASS** (including all 12 signed-pipeline cases)
  - `boot/tests/tui-smoke.sh`: **10/10 PASS**
  - `PHASE_VERIFY=... python3 boot/scripts/sign-release.py --self-test`: **24/24 PASS** (`PASS phase-verify accepts the delegated signed boot.json`)
  - `Cargo.lock` & `apps/lucid-desktop/src-tauri/Cargo.lock`: **0 bytes changed**

## Deliverables by Lane

- **Lane A — Authenticated DHT, Signed UTC Time, Delegated Verification & Multi-Mirror Failover:**
  - `crates/phase-artifact-server/src/dht.rs` & `crates/phase-net/src/discovery/mod.rs`: Signed expiring `phase-dht-manifest-v1` DHT records with `sha256(pub)` publisher key IDs and cold-start Kademlia re-publication.
  - `crates/phase-artifact-server/src/server.rs` & `crates/plasm/src/main.rs`: Nonce-bound Ed25519 `GET /v1/time` endpoint accepting raw 32-byte seeds or RFC 8410 Ed25519 PKCS#8 PEM/DER (`0600` enforced on Unix).
  - `crates/plasm/src/bin/phase_discover.rs`, `phase_verify.rs`, `phase_fetch.rs`, `crates/plasm/tests/discover_dht_loopback.rs`: Signed DHT discovery + bounded `--https-fallback`, `phase-delegation-v1` `--delegation` + `--min-generation` rollback guard, 2-of-2 distinct-signer `--sync-time` HTTPS time bootstrap (bypassing TLS cert dates only for signed time sync) + multi-mirror failover, and loopback integration tests.
- **Lane B — Offline Root/Delegated Signing, Internet-Default USB & Mirror Hosting:**
  - `boot/scripts/sign-release.py`, `boot/scripts/build-usb-image.sh`, `boot/scripts/release.sh`, `boot/configs/bootstrap-nodes.toml`, `boot/Makefile`: Offline root + delegated Ed25519 signer/verifier, Internet-default USB seed builder (`usb-internet`), optional Private Offline embedded mode, and `uki:` target.
  - `boot/initramfs/init`, `boot/initramfs/scripts/net-wifi.sh`, `boot/tests/pipeline.py`: Early RTC floor + Internet-only 2-of-2 signed UTC recovery before HTTPS manifest fetch, verified `/run/phase-boot-proof.json` handoff across `kexec`, and `phase.mode=private` Wi-Fi isolation.
  - `scripts/setup-cloud-relay.sh`: Opt-in `--enable-boot-mirror` Caddy HTTPS mirror + `--time-signing-key` wiring (preserving existing relay `identity.key`).
- **Lane C — Portable LUCID Console TUI:**
  - `boot/rootfs/usr/lib/phase/phase-console-tui.sh`, `prepare-wasm.sh`, `boot/rootfs/etc/systemd/system/lucidd.service`, `phase-tui.service`, `boot/scripts/switch-root.sh`, `boot/tests/tui-smoke.sh`: Verified `/run/phase-boot-proof.json` + live `/sys/block/*/stat` write telemetry, `[C]` streaming chat (Public Pool + Trusted Circle), `[J]` Trusted Circle join (spoken code + Nearby 6-digit SAS, RAM-only Connected drop-in), opt-in `[A]` Trusted Circle WASM toggle (default OFF, AC/battery check, Public Pool forbidden), and hardened `[S]` shell gate (`unlock-shell` unless `phase.dev=1`).
- **Lane D — Desktop Verified USB Downloader, Reproducible UKI & Refreshed Docs:**
  - `apps/lucid-desktop/src-tauri/src/usb_boot.rs`, `lib.rs`, `apps/lucid-desktop/src/lib/CreateBootUsbModal.svelte`, `api.ts`, `bootUsb.test.ts`: One-click HTTPS-only `"Download Latest Verified Boot Image"` with SHA-256 + root → `phase-delegation-v1` (`usb-image`, `stable`, `x86_64`, validity window) Ed25519 verification, macOS Full Disk Access preflight, and honest readback messaging (fails closed when `PHASE_BOOT_RELEASE_ED25519_PUBKEY` is unset).
  - `boot/scripts/build-uki.sh`, `boot/docs/ARCHITECTURE.md`, `boot/docs/THREAT-MODEL.md`, `memory-bank/releases/boot/M7_docs_secureboot.md`: Reproducible Secure Boot UKI builder with `phase.mode=` / `phase.nowrite=true` cmdline guards and updated design/threat documentation.

## Follow-Up Operator Gate

- Initialize production offline root + delegated Ed25519 release keys via `boot/scripts/sign-release.py init-root` / `delegate`, pass `PHASE_BOOT_RELEASE_ED25519_PUBKEY` at Desktop release build time, and deploy `--enable-boot-mirror` to US East + EU Frankfurt relays (preserving both relays' `identity.key`s).
