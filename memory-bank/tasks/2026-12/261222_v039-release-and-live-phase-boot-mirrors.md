# 261222_v039-release-and-live-phase-boot-mirrors

## Objective
Cut, Developer-ID sign, Apple-notarize, staple, and publish **`LUCID v0.3.9`** across all platforms (`macOS` Apple Silicon + Intel, `Linux` `x86_64` + `ARM64`, `Windows` `x86_64`), bring the **Phase Boot production offline Ed25519 keys & live US/EU HTTPS mirrors** online (`https://boot.phasebased.net` + `https://eu.boot.phasebased.net`) with `PHASE_BOOT_RELEASE_ED25519_PUBKEY` embedded into `v0.3.9` Desktop builds, upgrade both cloud web gateways to `lucidd 0.3.9` while preserving both relays' `identity.key` files byte-for-byte, and install notarized `v0.3.9` locally.

## Outcome
- **GitHub Releases (`v0.3.9` @ `3054b66`):** Published as latest stable (`isDraft: false`, `isPrerelease: false`, 13 assets including unified `SHA256SUMS.txt` across all 12 platform bundles).
  - `CI` (`51265398876`): **PASS** (all checks green)
  - `Website` (`51259291181`): **PASS** (`phasebased.net/releases.html` live with `v0.3.9`)
  - `Release Bundles` (`51265401491`): **11/11 PASS** (`cargo audit + cargo deny`, Linux `x86_64`/`aarch64`, macOS `aarch64`/`x86_64`, Windows `x86_64` CLI + Desktop + Azure Artifact Signing)
  - macOS signing/notarization (`scripts/sign-macos-release.sh --from-release v0.3.9 --publish v0.3.9`): **6/6 Apple notarizations accepted**, **4/4 `Notarized Developer ID` staples** (`aarch64` + `x86_64` CLI, `.app.zip`, `.dmg`).
- **Pre-Release Cross-Platform & CI Fixes:**
  - `1a19e54` / `6ec2027`: Tri-model PR audit (`#23`–`#29` across AGY, Codex, and Claude), merged PR #23, bumped `wasmtime` / `wasmtime-wasi` `36.0.24 → 36.0.25` and `pin-project-lite` `0.2.17 → 0.2.19` clearing `RUSTSEC-2026-0691` and `RUSTSEC-2026-0693`.
  - `b85a031`: Fixed non-deterministic Linux HuggingFace Hub snapshot ordering / cross-snapshot `mmproj` merge, skipped `mtp-*.gguf` drafts during catalog hydration, and prioritized `active_requests` ahead of `resident_models` in quorum telemetry (`839/839` `lucidd`, 6/6 CI green).
  - `3054b66`: Fixed Windows unit test failure in `apps/lucid-desktop/src-tauri/src/usb_boot.rs` (`check_volume_access` validating macOS `diskutil` POSIX mount points via `starts_with('/')` and `!trim_start_matches('/').is_empty()` rather than OS-dependent `Path::is_absolute()`, plus rejection assertions for `/`, `///`, and relative paths; `218/218` Windows Desktop tests green).
- **Phase Boot Production Keys & Live US/EU Mirrors:**
  - Provisioned production Ed25519 keys offline in `~/.config/phase-boot-keys/` (`0700`/`0600`):
    - Offline root key ID: `sha256:4a8681f0506200315a06bbe34516381f45d061fb1ded3cc1ca65876fc52dfb1a`
    - Embedded 64-hex public key (`PHASE_BOOT_RELEASE_ED25519_PUBKEY` GitHub Actions repo variable): `72cf5c9cfb07a831af69a3f8c4527dc70fe99d33a7e642feb68e7f0197e7b617`
    - 90-day delegated release key (`stable`, `arm64,x86_64`, valid through `2027-03-23T03:07:10Z`): `sha256:e2b98968e8d513a059429707a0ad878feb8a5fc37978a31d44b5fb312c987438`
    - Dedicated `/v1/time` signing key ID: `sha256:bc3206260fdf57a82bffca3d8b89beaa31b9b8e552c6f43d160dd3ba2e5e077a`
  - Added DNS A records for `boot.phasebased.net` (US East) and `eu.boot.phasebased.net` (EU Frankfurt).
  - Built and signed generation 1 `v0.3.9` `x86_64` Phase Boot release (`phase-boot-x86_64-usb.img`, `135,283,200` bytes, `sha256: f513e8d74472cb44d7b176a801ef7f7e854697148f4b00bf6632d1c06cad6671`) with embedded production `root.pub`, `delegation.json`, `time.pub`, and `PHASE_MIN_GENERATION=1`.
  - Deployed isolated `plasmd-boot-mirror.service` (`127.0.0.1:18090`, `--no-dht --no-mdns`, static unprivileged `phase-boot-mirror` user with `0600` `/etc/phase-boot/private/time.pem`, `ReadOnlyPaths`, `InaccessiblePaths=-/home/lucid/.config`) behind Caddy HTTPS on **both** `https://boot.phasebased.net` and `https://eu.boot.phasebased.net`.
  - **Live Cryptographic Verification:**
    - `phase-fetch --sync-time https://boot.phasebased.net/v1/time --sync-time https://eu.boot.phasebased.net/v1/time --time-key ~/.config/phase-boot-keys/time.pub --min-epoch 1735689600` passed 2-of-2 Ed25519 quorum (`1798005506`).
    - `phase-verify` (with `--delegation`, `--channel stable`, `--arch x86_64`, `--min-generation 1`, `--require-expiry`) and `boot/scripts/sign-release.py verify` + `shasum -a 256 -c` passed on full live downloads from **both** US East and EU Frankfurt mirrors, with `diff -rq` confirming byte-for-byte mirror parity.
- **US East & EU Frankfurt Web Gateway Upgrades:**
  - Upgraded `/home/lucid/.local/bin/lucidd-webgw` on both `https://chat.phasebased.net` and `https://eu.chat.phasebased.net` from `lucidd 0.3.8` → SHA-256-verified `lucidd 0.3.9` (`f5c2380b68d263efe9d2d7e7fb57a20ee5781293863a68795e5d0a304831a8ed`).
  - Verified both relays' `identity.key` files byte-for-byte **unchanged** before and after deployment (`lucidd-relay.service` left untouched and active).
  - Verified live `/api/gateway/health` (`status: ok`, `providers_online: 1`, `models_available: 1`) on both regions.
- **Local macOS Install & Verification:**
  - Installed Apple-notarized, stapled `LUCID.app` (`aarch64`) to `~/Applications/LUCID.app` and `lucidd 0.3.9` to `~/.local/bin/lucidd`.
  - Verified `codesign --verify --deep --strict`, `spctl --assess -vv` (`source=Notarized Developer ID`), `lucidd 0.3.9` version, and confirmed the production `PHASE_BOOT_RELEASE_ED25519_PUBKEY` is embedded inside `LUCID.app/Contents/MacOS/lucid-desktop`.

## Follow-Up Ops Automation Completed (`16bb7d9`, 2026-12-23)
- **Synced [scripts/setup-cloud-relay.sh](../../../scripts/setup-cloud-relay.sh):** Switched `plasmd-boot-mirror.service` from `DynamicUser=yes` + `LoadCredential` (`0440`) to static unprivileged `phase-boot-mirror` user + `0700` `/etc/phase-boot/private/` + `0600` `time.pem` (auto-migrating legacy paths; `bash -n` and `shellcheck -S error` clean).
- **Added `check-mirrors` to [boot/scripts/sign-release.py](../../../boot/scripts/sign-release.py):** Full live HTTPS root → delegation → manifest → DHT → USB `.sha256`/`.sig` + `HEAD` size + nonce-bound `/v1/time` Ed25519 signature + cross-mirror parity + TTL verifier, covered by `--self-test` loopback HTTP tests.
- **Daily GitHub Actions Dead-Man's Switch ([.github/workflows/runtime-maintenance.yml](../../../.github/workflows/runtime-maintenance.yml)):** Runs `check-phase-boot-mirrors` daily at `14:00 UTC` using public vars `PHASE_BOOT_RELEASE_ED25519_PUBKEY` & `PHASE_BOOT_TIME_ED25519_PUBKEY` (zero private keys in GitHub); auto-opens/updates deduplicated issue on alert and auto-closes on recovery (live run `51384279166` green).
- **Zero-Touch Local Key Custody, Auto-Renewal & Failsafes:**
  - Migrated `root.pem`, `release.pem`, and `time.pem` into macOS Login Keychain (`net.phasebased.phase-boot`) + AES-256-CBC/PBKDF2-600k encrypted iCloud Drive backup (`phase-boot-keys.tar.gz.enc`), round-trip verified both, and scrubbed plaintext PEMs from `~/.config/phase-boot-keys/`.
  - Installed and verified daily `launchd` auto-maintainer (`net.phasebased.phase-boot-ops`, `09:00` local + `RunAtLoad`, silent Keychain access, auto-rotates delegation `<30d`, auto-refreshes `boot.json` `<7d` for `21d` + syncs both mirrors preserving relay `identity.key`).
  - Installed silent-when-healthy daily Hermes `--no-agent` watchdog (`phase-boot-mirrors-watchdog`, `0 15 * * *` `America/Chicago`, public keys only) on `pipx` + quarterly macOS Calendar failsafe audit on `Work` starting `2027-03-09`.
