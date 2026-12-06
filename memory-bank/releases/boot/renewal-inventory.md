# Phase Boot Renewal Inventory and Clean VM Baseline

**Date:** 2026-12-06
**Baseline Commit:** `e1f30c0` (`main`)
**Branch:** `feat/boot-renewal-baseline`
**Roadmap Step:** Step 1 of the [December 2026 renewal acceptance sequence](./README.md#renewal-acceptance-sequence)
**Related ADR:** [Safe, open, global compute and Phase Boot renewal](../../decisions.md#2026-12-06-safe-open-global-compute-and-phase-boot-renewal)
**Related Inventory:** [Compute Daemon Consolidation Inventory](./daemon-consolidation-inventory.md)

---

## 1. Executive Summary and Scope Boundaries

This document establishes the Step 1 technical inventory, non-destructive VM build/check baseline, draft hardware/VM qualification matrix, and privacy/Tor threat-model gates for the Phase Boot December 2026 renewal track.

**Status and honesty boundaries:**
- The November 2025 Phase Boot implementation and historical lab observations are preserved; **no target has passed December 2026 build, hardware, distribution, or privacy qualification.**
- **Private**, **Connected**, and **Contributor** are **intended experience policies**, not currently shipped guarantees. Existing `internet`, `local`, and `private` kernel command-line contracts remain preserved during migration.
- Phase Boot does **not** claim shipped Tails-equivalent amnesia or anonymity. Tor connectivity (when future Tor transport is qualified) does not guarantee confidentiality from a remote compute provider.
- Apple Silicon Macs remain **VM-only** (`UTM`, `Parallels`, `QEMU aarch64`). Native Apple Silicon USB boot is not supported and is not claimed.

---

## 2. Codebase and Artifact Inventory Against `e1f30c0`

### 2.1 Build System (`boot/Makefile`)

| Area | Location | Current State / Findings | Renewal Action |
|---|---|---|---|
| Architecture & version | `boot/Makefile:9-14` | `ARCH ?= x86_64`, `VERSION := 0.1.0-M1`, `IMAGE_NAME := phase-boot-$(ARCH).img`. | Preserve target interface; version will be assigned only after Step 5 qualification. |
| Partition sizing | `boot/Makefile:31-34` | `IMAGE_SIZE := 4096` MB, `ESP_SIZE := 512`, `CACHE_SIZE := 1024`, `ROOTFS_SIZE := 512`. Conflicts with `boot/scripts/build-usb-image.sh:34-35` (`ESP_SIZE=256M`, `SEED_SIZE=1G`) and `boot/scripts/partition-layout.sh:30-31` (`ESP_SIZE=256M`, `SEED_SIZE=512M`). | Converge on a single canonical GPT layout spec in Step 2. |
| Kernel version drift | `boot/Makefile:37-40` | Declares unused `KERNEL_VERSION := 6.6.59` (kernel.org tarball) while `download-kernel.sh:17` and `docker-build-arm64.sh:50` pull unpinned Alpine `edge` `linux-lts`, and historical lab notes (`memory-bank/progress.md:480,502`) used Alpine `6.12.59` and Fedora `6.11.6`. | Pin one supported modern LTS kernel revision with verified signatures/checksums in Step 2. |
| Phase helper binary build | `boot/Makefile:299-372` | **Fixed in this branch:** previously pointed to stale `../daemon/Cargo.toml` and `../daemon/target/release/phase-{discover,verify,fetch}`. Updated to build from `../crates/plasm/Cargo.toml` via workspace `cargo build --release --locked -p plasm --bin phase-discover --bin phase-verify --bin phase-fetch` (with optional `RUST_TARGET` override), validate via `readelf`/`file` that each binary is a statically linked 64-bit Linux ELF (`statically linked` / `static-pie linked`, no `INTERP` or `NEEDED` shared libs) matching `ARCH` (`x86_64` or `arm64`) before copying, and fail closed on host-native, mismatched, or dynamically linked binaries. | Wire pinned Linux cross-compilation (`x86_64-unknown-linux-musl` / `aarch64-unknown-linux-musl`) in Step 2 container build. |
| ESP bootloader build | `boot/Makefile:199-257` | Copies host `systemd-boot` (`/usr/lib/systemd/boot/efi/systemd-boot{x64,aa64}.efi`) or builds standalone GRUB (`grub-mkstandalone`). Uses GNU `sed -i` (`boot/Makefile:254-255`), which is not portable to BSD/macOS `sed`. | Run ESP assembly inside pinned Linux container or replace `sed -i` with portable rewrite. |
| Initramfs archive build | `boot/Makefile:263-404` | **Improved in this branch:** now sorts paths (`LC_ALL=C sort -z`) and strips gzip mtime (`gzip -9 -n`). Still embeds host `busybox` and calls `mknod` (best-effort) without normalizing CPIO mtime/uid/gid/inodes. | Use GNU `cpio --reproducible` (or `gen_init_cpio`) with `SOURCE_DATE_EPOCH` inside pinned Linux container in Step 2. |
| Rootfs SquashFS build | `boot/Makefile:410-448` | Copies `boot/rootfs/*`, writes non-deterministic UTC build timestamp into `/etc/phase-version` (`boot/Makefile:437`), runs `mksquashfs -comp xz -b 1M`. | Replace build timestamp with `SOURCE_DATE_EPOCH` and pass `-all-root -mkfs-time` to `mksquashfs` in Step 2. |
| Full USB image assembly | `boot/Makefile:453-475,571-607` | Calls `dd`, `sgdisk`, and `boot/scripts/build-image.sh` (which requires `sudo` + Linux `losetup -P`). | Replace loop-mount root requirement with rootless partition image assembly (`mtools` / `mkfs.vfat` on partition slices + `dd conv=notrunc`) for clean CI builds. |
| QEMU test targets | `boot/Makefile:481-537` | **Fixed in this branch:** now resolves UEFI firmware across both Linux (`/usr/share/ovmf/OVMF.fd`, `/usr/share/qemu-efi-aarch64/QEMU_EFI.fd`, etc.) and macOS Homebrew (`/opt/homebrew/share/qemu/edk2-{x86_64,aarch64}-code.fd`) and fails closed if firmware is absent instead of silently dropping `-bios`. | Add automated serial expect/timeout smoke harness in Step 2. |
| Diagnostic colors & portability | `boot/Makefile:55-63,145-160,541-556` | **Fixed in this branch:** defined previously missing `COLOR_RED`/`COLOR_CYAN` and replaced `echo -n` with POSIX `printf`. | Complete for Step 1. |

### 2.2 EFI Layout (`boot/esp/`)

| File | Exact Contract | Findings / Risks |
|---|---|---|
| `boot/esp/loader/loader.conf:1-7` | `timeout 10`, `default internet.conf`, `console-mode max`, `editor no`. | `editor no` is good defense-in-depth against boot-menu cmdline tampering when Secure Boot is eventually enabled. |
| `boot/esp/loader/entries/internet.conf:4-7` | `linux /vmlinuz-x86_64`, `initrd /initramfs-x86_64.img`, `options phase.mode=internet phase.channel=stable console=tty0 console=ttyS0,115200 earlyprintk=efi,keep loglevel=8 ignore_loglevel fbcon=map:1 video=efifb:force`. | Hardcoded `x86_64` console/fbcon params (`ttyS0`, `earlyprintk=efi,keep`, `video=efifb:force`). When `ARCH=arm64`, `boot/Makefile:254-255` rewrites kernel/initrd filenames but leaves x86_64 `console=ttyS0` instead of `console=ttyAMA0,115200`. |
| `boot/esp/loader/entries/local.conf:4-7` | Same as above with `phase.mode=local phase.channel=stable phase.cache=enabled`. | Notice value mismatch: `local.conf:7` sets `phase.cache=enabled`, whereas `boot/initramfs/scripts/mode-handler.sh:36,130` checks `PHASE_CACHE="true"`. |
| `boot/esp/loader/entries/private.conf:4-7` | Same as above with `phase.mode=private phase.cache=disabled phase.nowrite=true`. | Intends read-only/ephemeral session, but `boot/initramfs/init:544-576` violates `phase.nowrite=true` before cmdline parsing (see Section 5). |
| `boot/esp/EFI/BOOT/grub.cfg:9-37` | Searches ESP by `--file /vmlinuz-x86_64`, fallback `--label PHASE_ESP`, fallback `--fs-uuid` (missing UUID arg at line 18). Menu entries mirror `systemd-boot`. | Line 18 `search --no-floppy --set=root --fs-uuid --hint-bios=hd0,gpt1 --hint-efi=hd0,gpt1` omits the UUID argument; label `PHASE_ESP` conflicts with `build-usb-image.sh:287` (`PHASEEFI`). |
| `boot/esp/EFI/BOOT/grub-arm64.cfg:1-35` | `timeout=5`, searches `--file /vmlinuz-arm64`, uses `console=tty0 console=ttyAMA0,115200 earlyprintk` for all 3 modes. | Matches QEMU `virt` / Parallels ARM64 PL011 UART (`ttyAMA0`). |
| 32-bit EFI (`BOOTIA32.EFI`) | Referenced in `memory-bank/progress.md:504` for vintage 2009 MacBook5,2. | Not generated by `boot/Makefile`; keep legacy 32-bit EFI explicitly out of primary Tier-1 support unless separately requested. |

### 2.3 Initramfs (`boot/initramfs/`)

| File | Role | Audit Findings (`file:line`) |
|---|---|---|
| `boot/initramfs/init:1-739` | PID 1 init script (`PHASE_VERSION="0.1.0-M3"`). | 1. **Privacy/No-Write Violation (`init:123-170,544-576,678-690`):** calls `mount_boot_partition` (`mount -t vfat -o rw`) and writes `/boot/MARKERS.txt` BEFORE `parse_cmdline` runs, then starts background `persist_logs_if_possible` and unconditionally mounts non-`sda` FAT devices RW to write `BOOT_SUCCESS` at lines 679-689 even when `phase.mode=private` or `phase.nowrite=true`.<br>2. **Verification Bypass (`init:321-485`):** `fetch_and_boot()` uses plain `wget`, greps `"download_url"` from `manifest.json`, and checks only `[ ! -s file ]` (non-empty) before invoking `kexec -l`/`kexec -e`. It never invokes `phase-verify` or `phase-fetch` and checks neither Ed25519 signatures nor SHA-256 hashes.<br>3. **Hardcoded ARM64 kexec cmdline (`init:427,439`):** appends `console=ttyAMA0 phase.mode=$PHASE_MODE` even on x86_64.<br>4. **Disconnected orchestrator:** `boot/initramfs/scripts/mode-handler.sh` is never called by `init`.<br>5. **Dead log source (`init:165`):** background loop copies `/run/phase-init.log`, which is never written by `init`. |
| `boot/initramfs/scripts/mode-handler.sh:1-402` | Intended Internet/Local/Private mode dispatcher. | Never invoked by `init`. Contains unimplemented M3 placeholders (`lines 125-139, 177-178, 289-290`), expects pre-existing `/tmp/phase-kernel` and `/tmp/phase-initramfs`, and sets up OverlayFS over an empty `/tmp/overlay-lower` (`lines 210, 309`). Uses bash-style `local` in `#!/bin/sh` (`SC3043`; works in BusyBox ash, fails in strict POSIX sh). |
| `boot/initramfs/scripts/kexec-boot.sh:1-301` | Standalone kexec helper (`--kernel`, `--initramfs`, `--cmdline`, `--dtb`). | Preserves `phase.*` and `console=*` params (`lines 134-152`). Does NOT zero ARM64 `/chosen/kaslr-seed` via `fdtput` (unlike `init:412-418`) and does not support `kexec -s` fallback. |
| `boot/initramfs/scripts/overlayfs-setup.sh:1-353` | OverlayFS mount helper (`--lower`, `--upper`, `--work`, `--merged`). | Respects `phase.nowrite=true` during mount write test (`lines 270-280`), verifies upper/work same-device via `stat -c '%d'`. |
| `boot/initramfs/scripts/net-init.sh:1-150` | Wired-first then optional `net-wifi.sh` dispatcher. | References `net-wifi.sh` (`lines 65,75,91`), which does not exist in `boot/initramfs/scripts/`. In `private` mode (`lines 83-97`), warns ISP may log traffic and performs direct clearnet init without Tor. |
| `boot/initramfs/scripts/net-wired.sh:1-183` | Brings up `eth*`/`en*` and runs `udhcpc`/`dhcpcd`. | **Telemetry/Leak (`lines 13,105-115,156`):** unconditionally pings `1.1.1.1` (Cloudflare DNS) to declare network `up`. In `local` (LAN-only) or `private` (Tor-only) modes, this both leaks packets to WAN and causes offline LAN setups to fail. |
| `boot/initramfs/scripts/net-diag.sh:1-129` | Interactive network diagnostics. | **Fixed in this branch:** replaced invalid `[ -f glob* ]` tests (`SC2144`) with POSIX loops at `lines 66-86`. Note: lines 39-61 ping `1.1.1.1`, `8.8.8.8`, and `google.com` on manual invocation (document clearnet warning for Private mode). |
| `boot/initramfs/scripts/plasm-init.sh:1-186` | Initramfs/post-boot `plasmd` launcher. | Searches `/bin`, `/usr/bin`, `/usr/local/bin` for `plasmd`; launches `plasmd start --config /etc/plasm/config.json` (`lines 123-127`). **Mismatch (`line 60`):** polls `http://localhost:4001/health`, but port 4001 in `boot/rootfs/etc/plasm/config.json:3` is a libp2p TCP multiaddr (`/ip4/0.0.0.0/tcp/4001`), not an HTTP server. Also `plasmd start` is discovery-only and does not register a compute worker (`crates/plasm/src/main.rs:468-473`). |
| `boot/initramfs/usr/share/udhcpc/default.script:1-113` | BusyBox `udhcpc` callback. | Configures IP, default gateway, `/etc/resolv.conf`, and `/tmp/network.{status,interface,ip,gateway}`. |
| `boot/initramfs/etc/{passwd,group}` | Minimal root/nobody accounts. | Present and clean. |

### 2.4 Seed Rootfs and `plasmd` Systemd Integration (`boot/rootfs/`)

| File | Exact Contract | Audit Findings |
|---|---|---|
| `boot/rootfs/etc/systemd/system/plasmd.service:1-32` | `ExecStart=/usr/bin/plasmd start --config /etc/plasm/config.json` (`line 9`), `NoNewPrivileges=true`, `PrivateTmp=true`, `ProtectSystem=strict`, `ProtectHome=true`, `ReadWritePaths=/var/lib/plasm`, `LimitNOFILE=8192`, `MemoryMax=512M`, `CPUQuota=50%`, `WorkingDirectory=/var/lib/plasm`. | Runs as root (no `User=`/`DynamicUser=`) and writes persistent node identity via `default_identity_path()` (`crates/plasm/src/main.rs:458-459`, resolving via `dirs::config_dir()` at `crates/phase-identity/src/default_path.rs:29-31` to `$XDG_CONFIG_HOME/phase/identity.key`, defaulting to `~/.config/phase/identity.key` on Linux). Under `ProtectHome=true` + `ProtectSystem=strict`, this fails unless `XDG_CONFIG_HOME`/`HOME` is directed inside `/var/lib/plasm` (an explicit CLI/env identity-path override does not currently exist and is proposed work for Step 3). Also note `boot/Makefile:410-448` does not install `/usr/bin/plasmd` into `rootfs-*.sqfs`. |
| `crates/plasm/systemd/plasmd.service:1-28` | Debian package unit (`crates/plasm/Cargo.toml:97`): `ExecStart=/usr/bin/plasmd start`, `MemoryMax=2G`, `LimitNOFILE=65536`. | Separate unit from `boot/rootfs/etc/systemd/system/plasmd.service`; same `ProtectHome=true` / identity-path interaction to audit in Step 3. |
| `boot/rootfs/etc/plasm/config.json:1-13` | `listen_addrs: ["/ip4/0.0.0.0/tcp/4001"]`, `peer_addrs: []`, `bootstrap_peers: []`, `max_concurrent_jobs: 2`, `limits: { max_memory_bytes: 67108864, max_cpu_cores: 1, max_timeout_seconds: 180 }`. | **Verified compatible** with `crates/plasm/src/config.rs:142-295`: `provide_wasm_enabled` defaults to `false`, `authorized_submitters` and `approved_module_cids` default to empty, limits are within ceilings (`<= 4` jobs, `<= 128 MiB`, `1` core, `<= 300s`). |
| `boot/rootfs/etc/profile:1-15` | Sets `PATH`, `PS1='phase-boot# '`, `PHASE_MODE`, `PHASE_VERSION="0.1.0-M1"`. | Version string still says `0.1.0-M1`. |
| `boot/rootfs/etc/{hostname,hosts,passwd,group,resolv.conf}` | Base minimal OS config. | Static `/etc/resolv.conf` and `/etc/hostname` should be reviewed for Private-mode fingerprinting hygiene. |
| `boot/examples/hello-job.sh:1-218` | Post-boot WASM demo calling `plasmd execute-job` or `plasmd run`. | Contains hardcoded developer paths `/home/user/phase/boot/examples/hello.wasm` (`lines 66,192,196`) and placeholder URL `https://github.com/yourusername/phase` (`line 166`). |

### 2.5 Boot Helper Binaries (`crates/plasm/src/bin/`)

| Binary | Source | CLI Surface | Critical Gaps Against December 2026 Gates |
|---|---|---|---|
| `phase-discover` | `crates/plasm/src/bin/phase_discover.rs:1-282` | `--arch`, `--channel`, `--ephemeral`, `--bootstrap`, `--timeout`, `--format [text\|json]`, `--quiet`. Queries Kademlia DHT key `/phase/{channel}/{arch}/manifest` in `Mode::Client`. | 1. `default_bootstrap_nodes()` is empty (`lines 267-274`).<br>2. No mDNS discovery (despite `boot/configs/modes.conf:22`).<br>3. No Tor/SOCKS5 transport.<br>4. Both `--ephemeral` and non-ephemeral branches generate fresh keypairs (`lines 95-107`).<br>5. No authentication on DHT record value (relies solely on downstream `phase-verify`). |
| `phase-verify` | `crates/plasm/src/bin/phase_verify.rs:1-343` | `--manifest`, `--key`, `--check-version`, `--update-version`, `--format [text\|json]`, `--quiet`. | 1. **Placeholder root key (`line 113`):** embeds `crates/plasm/keys/root.pub.placeholder` containing literal ASCII `PLACEHOLDER`; fails closed unless `--key` is supplied.<br>2. **Non-strict Ed25519 (`line 315`):** uses `key.verify(&hash, &signature)` instead of `verify_strict()` and does not call `!verifying_key.is_weak()` (violating shared invariant at `memory-bank/decisions.md:1237`).<br>3. **Unenforced expiration (`line 61`):** parses `expires_at` but never checks whether the manifest is expired.<br>4. **No minimum embedded version floor:** fresh/Private boots without `--check-version` cannot detect freeze/replay attacks.<br>5. **Unchecked `signed.data` binding:** verifies signature over `SHA-256(base64_decode(manifest.signed.data))` without asserting that the decoded JSON inside `signed.data` matches the outer `manifest.artifacts` / `manifest_version` fields! |
| `phase-fetch` | `crates/plasm/src/bin/phase_fetch.rs:1-373` | `--manifest`, `--output`, `--artifact [all\|kernel\|initramfs\|rootfs]`, `--retry`, `--timeout`, `--quiet`. | 1. **Hash format mismatch (`lines 355-356` vs `boot/schemas/manifest.schema.json:95`):** `phase-fetch` computes raw 64-char hex (`hex::encode(...)`) and compares `computed_hash != expected_hash`, whereas `manifest.schema.json` requires `"^sha256:[a-f0-9]{64}$"`. Valid schema manifests will fail hash comparison.<br>2. **Slice panic risk (`line 158`):** `&artifact.hash[..16]` panics if a malformed manifest supplies a hash shorter than 16 bytes.<br>3. **No HTTPS-only or Tor/SOCKS5 enforcement:** `reqwest::blocking::Client` accepts plaintext HTTP URLs without policy gating.<br>4. **Always writes `<artifact>.sha256` (`lines 239-240`):** callers must ensure `--output` is tmpfs in Private mode.<br>5. **IPFS fallback field ignored:** `Manifest` struct in `phase_fetch.rs:71-75` omits `ipfs`. |

### 2.6 Boot Manifest and Provider Contracts (Critical Schema Divergence)

There are currently **two incompatible boot manifest wire formats** in the repository:

| Dimension | Contract A: `BootManifest` (`ProviderServer` / `plasmd serve`) | Contract B: Schema & `phase-verify` / `phase-fetch` |
|---|---|---|
| Source of truth | `crates/plasm/src/provider/manifest.rs:55-85`, `generator.rs:52-100`, `signing.rs:33-102`, `server_adapter.rs:25-87` | `boot/schemas/manifest.schema.json:1-133`, `crates/plasm/src/bin/phase_verify.rs:53-97`, `phase_fetch.rs:54-75` |
| `manifest_version` | Fixed `u32` schema version (`1` only, `manifest.rs:114`) | Monotonic `u64` rollback counter (`>= 1`, `manifest.schema.json:15-19`) |
| `artifacts` shape | `HashMap<String, ArtifactInfo>` with `filename`, `size_bytes`, `hash` (`sha256:<hex>`), `download_url: Option<String>` | Fixed object `{ kernel, initramfs, rootfs?, dtbs? }` with `hash`, `size`, `urls: Vec<String>`, `ipfs?` |
| `signatures` shape | `[{ algorithm, key_id (hex), signature (hex), signed_at }]` over `SHA-256(serde_json::to_string(manifest_without_sigs))` | `[{ keyid, sig (base64) }]` + `signed: { data: "<base64 canonical JSON>" }` |
| Default signing behavior | `ProviderServer::new` constructs `ManifestGenerator::new(store, None)` (`server_adapter.rs:48`), so `/manifest.json` is served **unsigned** (`signatures: []`). | `phase-verify` requires `>= 1` valid signature (`phase_verify.rs:195-256`). |
| Current consumer | `boot/initramfs/init:345-346` (regex grep on `download_url`), `plasmd provider list` (`crates/plasm/src/main.rs:804-857`), boundary tests `boundary_artifact_server.rs` and `boundary_manifest_pipeline.rs`. | `phase-verify`, `phase-fetch`, `boot/docs/ARCHITECTURE.md`, `boot/docs/THREAT-MODEL.md`. |
| HTTP endpoints (`phase-artifact-server`) | `GET /`, `GET /health`, `GET /status`, `GET /manifest.json`, `GET /:channel/:arch/manifest.json`, `GET /:channel/:arch/:artifact` (Range/206 + `X-Artifact-Hash`), `GET /blobs/:prefix/:filename` (`crates/phase-artifact-server/src/server.rs:8-22`). | Expects full URLs in `urls[]`. |

**Step 2 Requirement:** Preserve Contract A (`BootManifest` wire format and `ProviderServer` boundary tests) without breaking legacy callers, while defining a single verified signed-manifest contract (either migrating boot clients to verified `BootManifest` with strict Ed25519 + canonical serialization + monotonic version + configured signing key, or serving a versioned v2 signed envelope alongside legacy `/manifest.json`).

---

## 3. Reproducible Non-Destructive Build and VM Check Baseline

### 3.1 Inventory of `boot/scripts/` and Step 1 Fixes Applied

| Script | Status on `e1f30c0` | Step 1 Safe Non-Destructive Fix Applied | Remaining Gaps (Step 2+) |
|---|---|---|---|
| `boot/scripts/deps-check.sh` | **Broken under `set -e`:** exited immediately on first missing tool (`mksquashfs`), never printing full report or install guidance; checked Linux firmware paths only. | Added `\|\| true` in check loops so full audit runs; added macOS Homebrew EDK2 firmware candidates (`/opt/homebrew/share/qemu/edk2-*-code.fd`). | None for Step 1. |
| `boot/scripts/build-initramfs.sh` | **Bug:** placed `initramfs.cpio` inside `$work_dir` causing `cpio: ./initramfs.cpio: Can't add archive to itself`; unsorted `find` and timestamped `gzip`. | Moved `cpio_file` to sibling `mktemp` cleaned via trap; sorted paths with `LC_ALL=C sort -z`; added `gzip -9 -n`; added `shasum -a 256` fallback. | On macOS BSD `cpio`, directory mtimes/inodes still vary across temp dirs (see Section 3.3). Step 2 Linux container should use GNU `cpio --reproducible` + `SOURCE_DATE_EPOCH`. |
| `boot/scripts/build-qcow2.sh` | **Runtime error (`SC2168`):** `local base=...` at top-level failed whenever `--output` was omitted; used unsafe `eval $cmd`. | Removed invalid `local`; replaced `eval` with bash array `"${cmd[@]}"`; added `shasum -a 256` fallback. | Verified end-to-end on macOS with synthetic raw image. |
| `boot/scripts/test-qemu-x86.sh` | Checked Linux OVMF paths only; appended both `-cpu qemu64` and `-cpu host` under KVM; hardcoded `-display gtk` (unavailable on macOS QEMU); unquoted `exec $QEMU_CMD`. | Added Homebrew EDK2 paths; mutually exclusive `-cpu`; Darwin `-display cocoa` vs Linux `-display gtk`; array `exec`; added `--dry-run` for non-destructive verification. | Add sibling ARM64 VM test runner or unified `--arch` mode in Step 2. |
| `boot/scripts/release.sh` | `SC2199` array concatenation in `[[ ... ]]` (`lines 292, 311`). | Fixed array membership checks (`" ${ARCHES[*]} " == *" <arch> "*`). | Depends on `build-usb-image.sh` path alignment (Step 2). |
| `boot/scripts/build-usb-image.sh` | Expects `build/esp-${ARCH}`, `build/rootfs.sqfs`, `initramfs*.cpio.gz`, and labels `PHASEEFI`/`PHASECACHE` — inconsistent with `boot/Makefile` (`build/esp`, `build/rootfs/rootfs-${ARCH}.sqfs`, `initramfs-${ARCH}.img`, `PHASE_ESP`/`PHASE_CACHE`). Requires `sudo` + `losetup`. | Documented only (preserved legacy interface; unify in Step 2). | Rootless image assembly + canonical paths/labels in Step 2. |
| `boot/scripts/build-image.sh` | Requires `sudo` + Linux `losetup -P`. | Documented only. | Replace with rootless partition assembly in Step 2. |
| `boot/scripts/build-rootfs.sh` | Clean `mksquashfs` wrapper; Linux-only on this host (missing `mksquashfs`). | Documented only. | Add `-all-root -mkfs-time` for reproducibility in Step 2. |
| `boot/scripts/partition-layout.sh` | Clean GPT creator; requires `sgdisk` + `sudo` for formatting. | Documented only. | Align partition sizes/labels with `Makefile` in Step 2. |
| `boot/scripts/download-kernel.sh` | Pulls unpinned Alpine `edge`, prompts interactively (`read -p` at line 286), does not verify APK signatures. | Documented only. | Pin kernel version + verify GPG/APK signatures + non-interactive mode in Step 2. |
| `boot/scripts/docker-build-arm64.sh` | Mounts only `boot/` (hiding `crates/plasm/`), pulls unpinned `ubuntu:22.04` and Alpine `edge` without signature checks, builds only `esp initramfs rootfs`. | Documented only. | Replace with pinned multi-arch Dockerfile (x86_64 + arm64) mounting repo root in Step 2. |
| `boot/scripts/write-usb.sh` | Destructive physical USB writer (Linux `blockdev`/`lsblk`/`stat -c`). | Not executed (destructive). | Add dry-run + explicit removable-media check before Step 5. |
| `boot/scripts/write-usb-mac.sh` | Ad-hoc 11-line snippet without shebang, hardcoded `diskutil eject disk21` and `fedora-initramfs-x86_64.img`. | Not executed (destructive). | Retire or replace with safe parameterized macOS helper in Step 2. |

### 3.2 Local macOS Host Tooling Audit (2026-12-06)

Checked on `Darwin 27.3.0 arm64` (Apple Silicon) without modifying host disks or system packages:

| Tool / Asset | Status | Path / Version | Notes |
|---|---|---|---|
| `qemu-system-x86_64` | Present | `/opt/homebrew/bin/qemu-system-x86_64` (v11.1.4) | Software TCG emulation on Apple Silicon |
| `qemu-system-aarch64` | Present | `/opt/homebrew/bin/qemu-system-aarch64` (v11.1.4) | Native ARM64 architecture (`-accel hvf` candidate for Step 2) |
| `qemu-img` | Present | `/opt/homebrew/bin/qemu-img` (v11.1.4) | Verified raw-to-QCOW2 conversion |
| EDK2 x86_64 UEFI firmware | Present | `/opt/homebrew/share/qemu/edk2-x86_64-code.fd` (and `-secure-code.fd`) | Detected by updated `deps-check.sh`, `test-qemu-x86.sh`, `Makefile` |
| EDK2 ARM64 UEFI firmware | Present | `/opt/homebrew/share/qemu/edk2-aarch64-code.fd` | Detected by updated `deps-check.sh`, `Makefile` |
| `docker` CLI | Present | `/opt/homebrew/bin/docker` (v29.10.1) | Daemon not accessed inside sandbox; container build runs on Linux CI or local Docker Desktop |
| `shellcheck`, `bash`, `sh`, `cpio`, `gzip`, `sha256sum`, `mtools`, `xorriso` | Present | Homebrew / macOS system | Non-destructive linting and staging verified |
| `mksquashfs`, `mkfs.vfat`, `mkfs.ext4`, `sgdisk`, `losetup`, `grub-mkimage`, `busybox` | Missing natively | Linux-only / not installed | Full disk image assembly requires Linux host or pinned Linux build container |

### 3.3 Non-Destructive Checks Executed in Step 1

Step 1 validation is explicitly scoped to disposable regular image files in `/tmp` and read-only host/repository diagnostics (zero writes to physical block devices, host disks, loop mounts, or `boot/build/`):

1. **Shell syntax checks (`sh -n` / `bash -n`)**: All 9 POSIX `initramfs` scripts and all 14 `boot/scripts/` + `boot/examples/` bash scripts passed with exit code `0`.
2. **ShellCheck error gate (`shellcheck -S error`)**: Zero errors across all maintained `boot/scripts/*.sh` (excluding legacy ad-hoc `write-usb-mac.sh`), `boot/initramfs/**`, and `boot/examples/hello-job.sh`.
3. **Dependency & Makefile targets**: `boot/scripts/deps-check.sh` completes full audit (reports 8 missing Linux image tools, confirms QEMU + EDK2 firmware for x86_64 and ARM64); `make -C boot help`, `make -C boot deps`, and `make -C boot verify` run cleanly with POSIX output.
4. **Initramfs staging (`boot/scripts/build-initramfs.sh --no-busybox`)**: Produced valid compressed `newc` CPIO archive in `/tmp` with zero `cpio` self-inclusion warnings. Double-run hash check confirmed that BSD `cpio` on macOS still embeds ephemeral temp-directory mtimes/inodes (`Run A` != `Run B`), proving that Step 2 reproducibility requires GNU `cpio --reproducible` (or `gen_init_cpio`) + `SOURCE_DATE_EPOCH` inside the pinned Linux builder.
5. **QCOW2 conversion (`boot/scripts/build-qcow2.sh`)**: Verified on a synthetic 1 MiB zeroed raw image in `/tmp` with omitted `--output` (previously broken by `SC2168`); produced `dummy.qcow2` (196 KiB, compat 1.1) and `dummy.qcow2.sha256`.
6. **QEMU x86_64 launch validation (`boot/scripts/test-qemu-x86.sh --no-graphics --dry-run`)**: Resolved `/opt/homebrew/share/qemu/edk2-x86_64-code.fd`, fell back cleanly to software emulation when `/dev/kvm` is absent, and printed a valid single-CPU-flag QEMU invocation.

### 3.4 Target Reproducible VM Build Pipeline (Step 2 Design Baseline)

To achieve reproducible, rootless, non-destructive VM builds for both `x86_64` and `arm64`:
- **Pinned Linux builder image** (digest-pinned Debian/Ubuntu or Alpine container) mounting the monorepo root read-only and writing outputs to an isolated build directory.
- **Deterministic timestamps & archive flags**: export `SOURCE_DATE_EPOCH` from git commit timestamp; use GNU `cpio --reproducible`, `gzip -9 -n`, `mksquashfs -all-root -mkfs-time "$SOURCE_DATE_EPOCH"`.
- **Rootless GPT + FAT32 assembly**: format ESP partition file with `mkfs.vfat` + populate via `mcopy` (`mtools`), place SquashFS into partition 2 slice, format empty ext4 cache partition via `mkfs.ext4 -d` or `mke2fs`, and splice into GPT image with `sgdisk` + `dd conv=notrunc` — eliminating `sudo` and `losetup` entirely.
- **Pinned kernel & static helpers**: pin kernel source/package version and verify upstream signatures/SHA-256 before extraction; cross-compile `phase-discover`, `phase-verify`, `phase-fetch` with `--locked` for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`.

---

## 4. Draft Hardware and VM Qualification Matrix

**Qualification Policy:** VM targets (`QEMU x86_64`, `QEMU aarch64`, Apple Silicon `UTM`/`Parallels`) must pass clean automated boot, verification, and privacy checks in Step 2 before physical USB hardware qualification begins. Historical November 2025 results are recorded for reference only and do **not** satisfy December 2026 acceptance gates.

### 4.1 Virtual Machine Targets (Tier-1 First)

| Target | Arch | Firmware | Acceleration | Historical Nov 2025 Evidence | Dec 2026 Renewal Status | Required Acceptance Gates |
|---|---|---|---|---|---|---|
| QEMU `q35` (`qemu-system-x86_64`) | `x86_64` | OVMF / EDK2 (`OVMF.fd` / `edk2-x86_64-code.fd`) | KVM (Linux) / TCG (macOS) | Booted Alpine `6.12.59` to BusyBox shell over serial (`progress.md:498`). | **Unqualified** (dry-run CLI verified on macOS host) | Signed manifest verify + SHA-256 fetch + kexec + read-only Private no-write proof + bounded local workload. |
| QEMU `virt` (`qemu-system-aarch64`) | `arm64` | `QEMU_EFI.fd` / `edk2-aarch64-code.fd` | KVM (ARM64 Linux) / HVF or TCG (Apple Silicon) | Booted Fedora `6.11.6` + auto-kexec via `phase.provider` (`progress.md:537-560`). | **Unqualified** (firmware/binary present on macOS host) | Same as QEMU x86_64 plus DTB `kaslr-seed` handling and serial `ttyAMA0` stability. |
| UTM (Apple Silicon macOS) | `arm64` | UEFI (EDK2) | Apple Virtualization / HVF | Untested (`tested-hardware.md:20`). | **Unqualified** (VM-only target for Apple Silicon) | Boot QCOW2/raw image cleanly with VirtIO net/block, verify modes and read-only media. |
| Parallels Desktop (Apple Silicon macOS) | `arm64` | UEFI | Apple Hypervisor | GRUB ARM64 config authored (`grub-arm64.cfg:2`); untested (`tested-hardware.md:19`). | **Unqualified** (VM-only target for Apple Silicon) | Boot raw/converted disk image, verify console and VirtIO networking. |
| VirtualBox / VMware Fusion & Workstation | `x86_64` | UEFI (EFI enabled) | VT-x / AMD-V | Untested (`tested-hardware.md:17-18`). | **Unqualified** (Tier-2 VM target) | Boot VDI/VMDK/ISO with UEFI enabled and NAT/Host-Only network modes. |

### 4.2 Physical Hardware Targets (Post-VM Qualification)

| Target | Arch | Firmware | Historical Nov 2025 Evidence | Dec 2026 Renewal Status | Notes / Constraints |
|---|---|---|---|---|---|
| Generic UEFI PC (Intel NUC, ThinkCentre, OptiPlex) | `x86_64` | 64-bit UEFI 2.0+ | Untested (`tested-hardware.md:26-30`). | **Unqualified** | Primary physical USB target after QEMU x86_64 passes. Secure Boot evaluation in Step 5. |
| Raspberry Pi 4 / Pi 5 (with EDK2 UEFI) | `arm64` | Third-party Pi UEFI | Untested (`tested-hardware.md:36-37`). | **Unqualified** | Requires SD/EEPROM UEFI firmware and DTB validation. |
| Ampere Altra / ARM64 Server | `arm64` | Standard SBBR UEFI | Untested (`tested-hardware.md:39`). | **Unqualified** | Standard ACPI/UEFI path (no custom DTB needed). |
| Vintage 2009 MacBook (`MacBook5,2`) | `x86_64` (32-bit EFI) | 32-bit EFI (`BOOTIA32.EFI`) | Reached BusyBox shell via `klog()`; USB mount & keyboard tty unresolved (`progress.md:475-522`). | **Historical / Out of Tier-1 Scope** | Preserved as historical lesson (`klog()` console pattern, OHCI USB module ordering); not a release blocker. |
| Apple Silicon Mac (bare-metal USB) | `arm64` | Apple iBoot (non-UEFI) | N/A (`tested-hardware.md:38,103`). | **Not Supported (VM Only)** | Native Apple Silicon USB boot is explicitly out of scope and must never be claimed. |

---

## 5. Privacy, Persistence, and Tor Threat-Model Gates

### 5.1 Policy Taxonomy (Intended Experience Policies vs Current Shipped State)

The following policy names define the **intended** Phase Boot user experience for the December 2026 renewal. They are **not** currently shipped guarantees and must not be marketed as completed until Step 4 independent verification passes:

| Intended Experience Policy | Legacy Mode Mapping | Intended Guarantees (Target State) | Current Audit Reality (`e1f30c0`) |
|---|---|---|---|
| **Private** (intended policy) | `phase.mode=private` (`phase.cache=disabled phase.nowrite=true`) | Read-only OS, RAM-only ephemeral state, zero unintended disk writes, ephemeral identity, local compute only unless Tor-qualified transport is explicitly active and verified, no unsolicited discovery/sharing. | **FAILS GATES:** `init:544-576,678-690` mounts FAT partitions RW and writes `MARKERS.txt` before parsing cmdline; `net-wired.sh:105-115` pings `1.1.1.1`; no Tor integration; `fetch_and_boot()` skips signature/hash checks. |
| **Connected** (intended policy) | `phase.mode=internet` / `phase.mode=local` | Consume authorized compute from trusted peers without granting remote peers execution access to this machine; explicit remote-data visibility and trust disclosures. | **PARTIAL / UNQUALIFIED:** `plasmd start` does not register a callable worker (`crates/plasm/src/main.rs:470-473`), but managed `lucidd` integration, UX disclosures, and signed netboot pipeline are not yet wired in Boot. |
| **Contributor** (intended policy) | None (explicit opt-in only) | Default **OFF**. Requires explicit workload-specific, revocable operator opt-in, approved workloads, and hard resource bounds. Booting, joining a network, or consuming compute MUST NEVER infer consent to contribute. | **DEFAULT-DENY FOR REMOTE CONTRIBUTION, UNINTEGRATED IN BOOT:** `plasm::config::Config::provide_wasm_enabled` defaults to `false` (`crates/plasm/src/config.rs:205`) and `lucidd` local-only WASM execution is default-disabled without explicit `--wasm-config` + `--wasm-artifacts` (`crates/lucidd/src/wasm_engine.rs:7-9`). For LUMEN, local `ImageEngine` availability is enabled in eligible `Auto`/`Worker` modes (`crates/lucidd/src/main.rs:2115-2118`, subject to operator-configured runtime/model files), while remote image contribution remains default-disabled (`share_images: false` at `crates/lucidd/src/image_engine.rs:230`). Boot itself lacks operator consent/revocation flow. |

**Explicit Non-Claims:**
- Phase Boot does **not** provide Tails-equivalent forensic amnesia, anti-cold-boot RAM wiping, MAC address anonymization, stream isolation, or Tor browser hardening. Do not claim Tails-equivalent privacy or anonymity without an independent security audit proving equivalent controls.
- Tor transport (once qualified in a future gate) protects network-layer routing metadata, **not** payload confidentiality from a remote compute provider. Any workload sent to a remote peer is visible to that peer.

### 5.2 Boot Data and Persistence Flow Map (Current Leaks Identified)

Applying privacy-by-design data-flow mapping across every store, log, and network boundary in `boot/`:

| Data / Artifact | Current Location | Purpose | Current Behavior (`e1f30c0`) | Violation / Gate |
|---|---|---|---|---|
| Boot stage markers (`MARKERS.txt`) | `/boot/MARKERS.txt` on first mountable FAT partition (`boot/initramfs/init:554,684`) | Legacy 2009 MacBook debugging | Written unconditionally to RW-mounted host/USB FAT partitions before `parse_cmdline`. | **CRITICAL LEAK:** writes to physical media in `private`/`nowrite` mode; may even mount an internal disk's EFI partition! Must be gated behind explicit debug opt-in and forbidden in Private/`nowrite`. |
| Init log sync (`phase-init.log`) | `/boot/phase-init.log` (`boot/initramfs/init:160-170`) | Legacy debugging | Background loop attempts continuous `cp` + `sync` to `/boot`. | **CRITICAL LEAK:** persistent write violation in Private mode. |
| Connectivity probe ICMP | `1.1.1.1` (`net-wired.sh:13,108`), `8.8.8.8` + `google.com` (`net-diag.sh:39-61`) | Network liveness check | Sent automatically on boot in all modes (`net-wired.sh`). | **NETWORK LEAK:** clearnet third-party ping in Local (LAN-only) and Private modes. |
| DHCP client hostname / lease state | `/etc/resolv.conf`, `/tmp/network.*` (`default.script:85-98`) | Network bring-up | Volatile in initramfs tmpfs, but transmits standard DHCP requests on local link. | Acceptable in tmpfs; Private mode must suppress identifying hostnames and document LAN exposure. |
| Persistent node identity (`identity.key`) | `$HOME/.config/phase/identity.key` (`crates/plasm/src/main.rs:458-459`) | libp2p PeerId & receipts | Persisted on disk by `plasmd start`; ephemeral in `phase-discover`. | Private mode must use RAM-only ephemeral identity (`tmpfs`) and never touch persistent storage. |
| Artifact cache & rollback counter | `/cache/phase/`, `/cache/version` (`mode-handler.sh:184`, `phase_verify.rs:143`) | Local-mode offline boot & rollback guard | Local mode only (partially implemented). | Must be disabled in Private mode; Local mode must re-verify SHA-256 on every cache hit (`boot/docs/THREAT-MODEL.md:501-522`). |
| Future optional encrypted persistence | None shipped | Explicit user-chosen persistent state | Not implemented. | Must remain opt-in only, encrypted at rest, never mounted automatically in Private mode. |

### 5.3 Mandatory Release Security and Privacy Gates (Steps 2-5)

Before any December 2026 Phase Boot build may be promoted from development to public release, every gate below requires reproducible verification evidence:

1. **Gate P1 — Strict Read-Only & No-Write Enforcement:**
   - Parse `/proc/cmdline` before probing or mounting any block device.
   - When `phase.mode=private` or `phase.nowrite=true`, never mount any block device read-write, never write `MARKERS.txt` or persistent logs, and mount ESP/seed media read-only (`-o ro`).
   - Verify via QEMU disk-image SHA-256 before and after a full Private-mode boot cycle (byte-identical disk image).
2. **Gate P2 — Independent Cryptographic Verification Before `kexec`:**
   - Wire `phase-verify` and `phase-fetch` (or unified verifier) into the actual `init` / `mode-handler.sh` boot path; fail closed on any verification error (no unsigned fallback).
   - Enforce `ed25519_dalek::VerifyingKey::verify_strict` and `!key.is_weak()`, check `expires_at`, bind `signed.data` to parsed manifest fields, replace `keys/root.pub.placeholder` with a real release trust anchor + rotation/revocation plan, and reconcile the `BootManifest` vs `manifest.schema.json` / `sha256:` divergence.
   - Keep verification trust completely independent of discovery (DHT/mDNS/provider URLs remain untrusted).
3. **Gate P3 — Network Isolation & Tor Qualification:**
   - Remove automatic clearnet pings (`1.1.1.1`) in Local and Private modes.
   - In Local mode, restrict discovery and fetches to LAN/cache without WAN egress.
   - In Private mode, treat Tor transport as an explicit security gate: either route approved traffic through a qualified Tor/SOCKS5 boundary with fail-closed leak tests (packet capture proving zero clearnet DNS/TCP/UDP leaks) or stay strictly offline/local-compute-only. Never silently fall back from Tor to clearnet.
4. **Gate P4 — Consent, Default-Deny Contribution, and Managed Engine Alignment:**
   - Integrate the versioned headless-capable `lucidd` managed engine (Step 3) without introducing competing compute daemons or bypassing `lucidd`'s default-deny WASM (`crates/lucidd/src/wasm_engine.rs`) and LUMEN (`crates/lucidd/src/image_engine.rs`) boundaries.
   - Contributor mode remains off by default, requires explicit workload-specific allowlists and resource caps, and supports immediate revocation.
   - Treat signed receipts as provenance and output-transcript integrity, never as mathematical proof of honest computation by an untrusted remote peer (`memory-bank/decisions.md:1237`).
5. **Gate P5 — Reproducible Supply Chain & Kernel Qualification:**
   - Eliminate unpinned Alpine `edge` and unverified APK downloads; pin kernel, initramfs toolchain, and container digests.
   - Produce verifiable SHA-256 checksums and signed release artifacts; evaluate UEFI Secure Boot (`shim` + MOK / signing chain) and document residual physical-access risks honestly.
