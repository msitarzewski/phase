# 261213_phase-boot-step3-kexec-uefi-dht

**Date:** 2026-12-13  
**Commits:** `b88818c` (Lane A), `ac273d5` (Lane B), `5c9b67d` (merge), `e6b9452` (Demo 3 / UEFI / live chat integration), `f135408` (cross-model audit remediation)  
**Wave:** `wave-phase-boot-step3` (2 parallel Glass tabs + Agent Room + dual cross-model Codex ↔ Claude adversarial audit)

## Objective

Complete **Phase Boot Step 3**: prove a real, uninterrupted end-to-end **Phase Boot** `kexec` flow in QEMU on both `x86_64` and `ARM64` — including real EDK2 UEFI (`systemd-boot`) firmware, automatic libp2p Kademlia DHT manifest discovery, Ed25519 signature + guest RTC freshness verification, SHA-256 kernel + initramfs verification, handoff into a compact read-only Debian 13 SquashFS (`<120 MiB` compressed) with RAM overlay, supervised unprivileged `lucidd v0.3.8`, cryptographically verified local WASM execution (`17 + 25 = 42`), opt-in live LUCID Public Pool chat, and byte-identical zero-write disk guarantees — while preserving Contract A (`plasmd serve` HTTP endpoints, `ManifestGenerator`, PHP `plasmd run --quiet`) and `Cargo.lock` 100%.

## Outcome

- **Artifact Sizes (well under 120 MiB cap):**
  - `x86_64`: **41.73 MiB** (`43,761,664` bytes) Debian 13 `xz` SquashFS target, **8.4 MiB** static Phase Boot seed
  - `ARM64`: **37.32 MiB** (`39,133,184` bytes) Debian 13 `xz` SquashFS target, **8.0 MiB** static Phase Boot seed
- **Live QEMU Verification (Post-Audit Hardened Builds):**
  - **Demo 1 (Direct Target OS):** `x86_64` ✅ PASS · `ARM64` ✅ PASS
  - **Demo 2 (Signed Local Provider → `kexec`):** `x86_64` ✅ PASS · `ARM64` ✅ PASS
  - **Demo 3 (Automatic DHT Discovery → `kexec` + Live LUCID Public Chat):** `x86_64` ✅ PASS (43s) · `ARM64` ✅ PASS (50s)
  - **Demo 3 EDK2 UEFI (`systemd-boot` → Seed → DHT Discovery → `kexec` → Debian 13 → `lucidd 0.3.8` → Local WASM `17+25=42` `Receipt verified: true` + Live LUCID Public Pool Chat `answer=42` `gateway_reported=receipt_verified`):**
    - `x86_64` ✅ PASS (45s, live chat 3,098 ms, UEFI disk SHA-256 `33e8a39a…` identical before/after = 0 writes, distinct seed vs. target kernel `boot_id`s)
    - `ARM64` ✅ PASS (66s, live chat 204 ms, UEFI disk SHA-256 `397bd337…` identical before/after = 0 writes, distinct seed vs. target kernel `boot_id`s)
  - **Invalid RTC (`check-rtc`, pre-2025 clock):** `x86_64` ✅ REJECTED · `ARM64` ✅ REJECTED (fail-closed before verification/handoff)
- **Automated Test & Lint Gates:**
  - **279+ Rust tests passing** (`phase-artifact-server`, `plasm` including 6 real two-binary loopback DHT discovery tests + Contract A boundary & PHP receipt tests, `phase-manifest`, `phase-receipt`, `phase-protocol`, `phase-identity`)
  - **22/22** `boot/tests/smoke-verify.sh` checks passing (30 shell syntax checks, cmdline/console validation, Internet/Local DHT policy & Private isolation, deterministic `newc`, all 12 signed pipeline tests)
  - `cargo fmt --check` clean · `cargo clippy -p phase-artifact-server -p plasm --all-targets -- -D warnings` clean · `Cargo.lock` untouched (0 new crates)

## Files Modified

- **Lane A (`boot/**`):**
  - `boot/scripts/Dockerfile.vm`, `boot/scripts/build-linux.sh`, `boot/scripts/download-kernel.sh`, `boot/scripts/switch-root.sh`, `boot/Makefile`, `boot/.gitignore` — Pinned Linux Docker build for static musl `phase-{discover,verify,fetch}`, `kexec`, ARM64 `fdtput`, `jq`, and Debian 13 `lucidd`; VirtIO net + SquashFS/OverlayFS/loop kernel modules in both seed & target kernel #2; `<120 MiB` read-only Debian 13 SquashFS embedded in signed target initramfs with proper `switch_root` into `systemd`.
  - `boot/initramfs/init`, `boot/initramfs/scripts/net-{init,wired}.sh`, `boot/initramfs/usr/share/udhcpc/default.script` — Guest UTC clock logging & `floor >= 1735689600` / `now >= floor` fail-closed RTC enforcement, `phase.bootstrap=` / `phase.provider=` / opt-in `phase.livechat=1` handling with strict Private mode lockdown, Local-mode private-IP bootstrap validation, and `PHASE_BOOTSTRAP_PEERS` env clearing.
  - `boot/rootfs/etc/systemd/system/lucidd.service` (replaced obsolete `plasmd.service`), `boot/rootfs/usr/lib/phase/prepare-wasm.sh`, `boot/rootfs/etc/resolv.conf` — Supervised unprivileged `lucidd` (`User=lucid`, RAM-only `/run/lucid`, loopback `127.0.0.1:11434`, safe offline/consume-only flags, DHCP DNS propagated on overlay).
  - `boot/schemas/manifest.schema.json`, `boot/tests/pipeline.py`, `boot/tests/qemu-smoke.sh`, `boot/tests/guest-check.{sh,service}`, `boot/tests/smoke-verify.sh` — Separate signed Contract B `boot.json` served alongside untouched Contract A endpoints; automated `demo1`, `demo2`, `demo3`, `demo3-uefi`, `check-rtc`, and opt-in `LIVE_CHAT=1` harnesses.
- **Lane B (`crates/phase-artifact-server/**`, `crates/plasm/**`):**
  - `crates/phase-artifact-server/src/dht.rs`, `crates/phase-artifact-server/src/lib.rs` — `decode_manifest_record`, `RecordRejection`, `ManifestRecord::check_fresh_at` (14h bidirectional boot clock-skew tolerance), `canonical_arch` (`arm64`/`aarch64`), `validate_dht_label`.
  - `crates/plasm/src/bin/phase_discover.rs` — Repeatable `--bootstrap` (+ `PHASE_BOOTSTRAP_PEERS`), `--local-provider` URL & `LocalOnlyTransport` dial-layer enforcement (blocks public IPs before `connect(2)`), independent pinned `tokio::select!` deadline timer, `found.record.key == key` verification, JSON + legacy plain-URL decoding.
  - `crates/plasm/src/main.rs`, `crates/plasm/tests/discover_dht_loopback.rs` — Real Kademlia `publish_kad_record` + half-TTL refresh in `plasmd serve` (`--manifest-url`, `--dht-listen`, `--dht-bootstrap`, `--dht-addr-file`, `--dht-identity`), honest mDNS status, exclusive `create_new(true)` `0600` atomic `--dht-addr-file` publishing, `--dht-identity` artifact-tree exclusion + symlink/mode checks, wildcard `--bind` guard, and 6 real two-binary loopback integration tests.

## Cross-Model Adversarial Audit Summary

- **Auditors:** Claude Opus 5.5 (`boot/**` + integration) and Codex GPT-6.3-Astra (`crates/**` + cross-lane boundary), strictly read-only.
- **Findings:** 0 Critical; 3 High (Local-mode public-IP dialing/referrals, predictable `.tmp` symlink risk on `--dht-addr-file`, `--dht-identity` placement/symlink/parent-mode handling) + key Medium/Low items (`found.record.key` check, strict `--dht-bootstrap` parser, wildcard `--bind` guard, `floor >= 1735689600` & `now >= floor`, `console=` quote sanitization, `PHASE_BOOTSTRAP_PEERS` unset, honest `gateway_reported=receipt_verified` live-chat label & model sanitization).
- **Resolution:** All remediated in `f135408` with unit & shell regression tests and re-verified live on both `x86_64` and `ARM64` EDK2 UEFI boots.

## Open Follow-Ons (Next Steps)

- Physical USB hardware qualification (generic Debian kernels with USB storage/HID drivers rather than cloud kernels) and production root-key provisioning (Step 4/5).
- Record filtering or signed DHT pointers in `phase-net` (noted by Lane B review; signed manifests already prevent malicious boot execution).
