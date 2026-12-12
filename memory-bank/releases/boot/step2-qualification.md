# Phase Boot Step 2 qualification

**2026-12-12 · Partial qualification · Base `92905bb` plus uncommitted Lane 4 changes**

Both QEMU architectures booted the offline Private seed through EDK2 and by direct kernel load. The writable VM disks were byte-identical after shutdown. The signed manifest and artifact pipeline passed separately on the host. **A live, signed network boot through kexec remains unqualified.** No public release or new version is assigned.

This record updates the [Step 1 inventory](./renewal-inventory.md#5-privacy-persistence-and-tor-threat-model-gates) for the [renewal acceptance sequence](./README.md#renewal-acceptance-sequence). The historical hardware results remain separate.

## What ran

| Check | Result |
|---|---|
| `cargo fmt --check` | Passed |
| `cargo clippy -p plasm --all-targets -- -D warnings` | Passed |
| `cargo test -p plasm --test boundary_artifact_server --test boundary_manifest_pipeline` | 2 passed, 0 failed, 0 ignored |
| `cargo test -p plasm --bins` | 25 passed, 0 failed, 0 ignored. Verify 8, Fetch 5, plasmd 12, Discover 0 |
| `sh -n` and ShellCheck error gate | All 26 shell files passed on macOS. ShellCheck used explicit `-s sh` for the profile and legacy macOS snippet without shebangs. No USB writer was executed. |
| `boot/tests/smoke-verify.sh` | 19 PASS lines. Nine cover syntax, command line, three no-write paths, network, two GRUB/loader comparisons and archive reproducibility. Ten cover the signed pipeline. |
| Pinned Debian inputs | All six packages matched the SHA-256 values from authenticated package indexes. A corrupted kernel package failed before extraction. |
| Linux image builds | Two independent builds of each architecture's initramfs, VM disk and SquashFS matched byte-for-byte. |
| `boot/tests/qemu-smoke.sh` | 4/4 boots passed. Two direct and two UEFI. Each reached recovery, saw the VirtIO block device, printed mounts and powered off. |

The host was Darwin 27.3.0 arm64 with QEMU 11.1.4, EDK2, mtools 4.0.50, BSD cpio, Python 3.15, OpenSSL 4.1.1 and Docker. Native BusyBox, mksquashfs, mkfs.vfat, sgdisk, mkisofs, Podman and Colima were absent. The Linux builder used the cached Debian bookworm-slim image `sha256:734a72b3d6142a71993b4bc580ca01d8ca687f77a2c422d96a961d3376b179bc`, Python 3.11.2, mtools 4.0.32 and squashfs-tools 4.5.1. Build tools ran in disposable containers with read-only source mounts and temporary output directories. The loopback tests required socket permission. No coverage percentage was measured.

## Boot and trust boundaries

- `boot/initramfs/init:18-86,245-267` starts with command-line parsing and restrictive defaults. Fresh Linux initramfs userspace cannot read `/proc/cmdline` without procfs. On that path the parser first mounts **only read-only procfs**. Every other mount and all runtime writes follow parsing. The seed never scans or mounts boot media, persists logs or writes markers. Conflicting modes fail closed. Private disables networking and cache even with a provider or `phase.nowrite=false`. An explicit no-write flag stays set across subsequent false flags and reaches the next kernel with `ro`.
- `boot/initramfs/scripts/net-wired.sh:110-153` considers a DHCP address sufficient. Local skips DHT and needs a direct local provider for network boot. `boot/esp/EFI/BOOT/grub.cfg:9-26` and `boot/esp/EFI/BOOT/grub-arm64.cfg:12-34` find the architecture-specific kernel by file (note: `search --file` remains first-match if multiple Phase ESP media are attached simultaneously). The ambiguous UUID and label fallbacks are gone. Both loader families set explicit mode, cache and no-write flags. The existing public entry is named Internet.
- `boot/initramfs/init:147-200` retrieves a bounded envelope into a fresh directory under `/run`, checks a provisioned key, expiry (enforcing the build-time `/etc/phase/not-before` Unix-epoch floor via `--not-before` to defeat clockless/dead-CMOS replay of manifests that expired before the seed was built), architecture and channel, then requires successful size and SHA-256 verification before either kexec load method. Manual retries reuse this path at `boot/initramfs/scripts/mode-handler.sh:9-16`. Missing keys, helpers and failed checks leave the seed in recovery.
- `crates/plasm/src/bin/phase_verify.rs:291-355` rejects weak keys, verifies Ed25519 strictly over SHA-256 of decoded `signed.data`, compares every JSON field outside `signed` and `signatures` with that payload (including extension fields), and reports the verifying key's `sha256:` fingerprint rather than the unsigned outer `keyid`. The time-injected check rejects malformed timestamps and expiry at or before `max(now, not_before)`. The schema allows an omitted expiry for standalone callers. PID 1 requires it with `--require-expiry`.
- `crates/plasm/src/bin/phase_fetch.rs:108-139,212-263,334-433` accepts exactly 64 hex digits with an optional `sha256:` prefix. HTTPS is the default. Explicit `--local-provider` limits HTTP and HTTPS to loopback, pinned localhost, RFC 1918 IPv4 or IPv6 unique-local addresses. Proxy discovery and redirects are disabled. The downloader checks length while streaming and publishes only matching files.
- The [two wire formats](./renewal-inventory.md#26-boot-manifest-and-provider-contracts-critical-schema-divergence) remain distinct. Contract A and its provider tests were left intact. Network boot requires the signed envelope in `boot/schemas/manifest.schema.json:7-103`. Set `phase.provider` to the full signed JSON URL or a base serving that envelope at `/manifest.json`. A legacy unsigned response fails. Discovery supplies only a URL.

The host fixture at `boot/tests/pipeline.py:54-138` generates an ephemeral Ed25519 key with OpenSSL and serves real bytes on 127.0.0.1. It drives the shell provider path with both compiled CLIs, fixes the test architecture to x86_64 and records kexec arguments without executing a host kernel. Only the valid case reached load and execute. The nine negative cases cover changed bytes of equal size, short hash, modified outer fields, expired or missing expiry, unsigned manifest, wrong architecture, plaintext Internet provider and redirect.

## Reproducibility evidence

All runs used `SOURCE_DATE_EPOCH=1797096705` (2026-12-12 17:31:45 UTC). `boot/scripts/build-initramfs.sh:177-233` emits sorted newc entries with stable inodes, modes, device nodes, owner, timestamps, `/etc/phase/not-before`, and gzip header. Changing the epoch changed the archive. After the cross-model gate added `/etc/phase/not-before` + `--not-before`, the host source-only archive without BusyBox hashed deterministically to `2558f7f2ec938d94463e92cfe260de8de99d740c528ac0182e84c87e043b0072` (earlier pre-gate host hash before `/etc/phase/not-before` was `89612c7c88fcc666fbdd582682b4e14d8e97934e16d3ee53f23d886faad53723`; the Linux container and QEMU digests below were captured prior to adding `/etc/phase/not-before`). `boot/scripts/build-rootfs.sh:98-108` sets both filesystem and entry times. `boot/Makefile:409-446` assembles a 128 MiB FAT32 UEFI seed using mtools, without sudo or loop devices.

Each SHA-256 below applies to **both** independent Linux builds. These used the normal `/init` entry with static BusyBox. SquashFS was built and inspected separately. The VM disk contains only the seed.

| Artifact | x86_64 | arm64 |
|---|---|---|
| Initramfs | `33d0151480115825e1f70c46e275bcf5caa7bd799e186220912be9489162d029` | `32b7ae99610b339f86ef5706d35816558a2eff01bc034433d5f5dfbd6e5be951` |
| EFI disk | `8a8875c65325ddab8b32f87ef18e170269ebf2c6f544b44200e8b66684169546` | `4e91f83d79f1ce70582220ccab2f7bb4629425ef7d2210a45d6fe4eb6fd3ae4d` |
| SquashFS | `a984d9e83687ab6b34e5068cbf36140c417315bf587dbb19247556621c1e5104` | `b166abe5cd7e127894ad56d7c41b18fe2b1829e338550126c42a69ad20a24c87` |

### QEMU serial evidence

QEMU used TCG, 512 MiB RAM, no NIC, a writable disposable VirtIO disk and, for UEFI, a separate copy of the firmware variables. The Debian cloud kernels package VirtIO block support as a module. The smoke archive adds `/smoke-init` to load that module and immediately exec the repository's `/init` as PID 1 (`boot/tests/qemu-smoke.sh:17-46`). This accounts for a different archive from the Linux comparison above. The runner saves full `serial.log` and `qemu.log` files in each printed temporary directory, imposes a 90-second deadline and checks guest output plus the disk digest (`boot/tests/qemu-smoke.sh:65-121`).

| SHA-256 | x86_64 q35 | arm64 virt |
|---|---|---|
| Smoke initramfs, both load paths | `9f9d235111d94c766b9d59bd401d6613196b0f78bb7da8bda379e01773e9487c` | `4676ce00341d62dfc674395eaaef84153c230c41e0f03e361feae763afb953e5` |
| UEFI disk, both builds and after shutdown | `2efd14a24b12a85391035b34e5150d1d2f1ae822f0ba123d46da55fddb856223` | `b2d45f56846b4637463e9e661efce5de7c174bda4a941c6c4d8d63fc1ce527bd` |
| UEFI serial transcript | `63a176e5bc382721b31574b17735ca62ee7aabbe5d068bfa6e892ce82291473a` | `0eae1293aa701b60ddf6d26393e88fb13150ec59989d300093490fe9d0472e60` |
| Direct serial transcript | `edf47b26bba22bd41dde6af6e236153d2b6cc1573fcc452e880abebfb03c84b8` | `70cc40b9cf4f26093456b1f03928b8121bdead9637eac36a3cccbeedb121d870` |

Both direct runs used a 16 MiB scratch FAT volume with SHA-256 `4253a03d5af23214bd500d75aa0e2edb6dcb38b1de173e1d985fd48a87d588dd` before and after poweroff. Selected verbatim UEFI serial lines follow.

**x86_64**

```text
[    0.040563] Kernel command line: initrd=\initramfs-x86_64.img rdinit=/smoke-init phase.mode=private phase.cache=false phase.nowrite=true console=tty0 console=ttyS0,115200
PHASE_BOOT: mode=private nowrite=true cache=false
PHASE_BOOT: private offline
PHASE_BOOT: recovery ready
6.12.121+deb13-cloud-amd64
proc /proc proc ro,nosuid,nodev,noexec,relatime 0 0
MEDIA-OK
[    2.647862] reboot: Power down
```

**arm64**

```text
[    0.000000] Kernel command line: initrd=\initramfs-arm64.img rdinit=/smoke-init phase.mode=private phase.cache=false phase.nowrite=true console=tty0 console=ttyAMA0,115200
PHASE_BOOT: mode=private nowrite=true cache=false
PHASE_BOOT: private offline
PHASE_BOOT: recovery ready
6.12.121+deb13-cloud-arm64
proc /proc proc ro,nosuid,nodev,noexec,relatime 0 0
MEDIA-OK
[    1.375581] reboot: Power down
```

ARM64 EDK2 also emitted image-start errors, a failed page-range lookup and TPM capability warnings before loading Linux. Both recovery shells reported job control disabled. Neither guest showed a mounted block device. The digest covers the test disk only, excluding firmware variables and host logs.

## Repeat the checks

From the repository root, use Bash, Python 3, OpenSSL with Ed25519, Rust, cpio, ar, xz, tar, make, mtools and QEMU. The Linux SquashFS check also uses squashfs-tools. The tested Debian inputs were downloaded through APT, then supplied to `boot/scripts/download-kernel.sh:78-136` via `PHASE_VM_PACKAGES` pointing to the cached packages. Without that variable the VM path retrieves the pinned files over HTTPS and checks the same digests. An unavailable revision must fail rather than silently change inputs.

```sh
set -eu
export SOURCE_DATE_EPOCH=1797096705
scratch=$(mktemp -d)
boot/tests/smoke-verify.sh
for arch in x86_64 arm64; do
    inputs="$scratch/$arch"
    boot/scripts/download-kernel.sh --vm --arch "$arch" --output "$inputs"
    boot/tests/qemu-smoke.sh "$arch" "$inputs/vmlinuz-$arch" "$inputs/busybox" "$inputs/virtio_blk.ko.xz"
    case "$arch" in
        x86_64) code=x86_64; vars=i386 ;;
        arm64) code=aarch64; vars=arm ;;
    esac
    fw=/opt/homebrew/share/qemu
    EFI_LOADER="$inputs/loader.efi" UEFI_CODE="$fw/edk2-$code-code.fd" UEFI_VARS="$fw/edk2-$vars-vars.fd" \
        boot/tests/qemu-smoke.sh "$arch" "$inputs/vmlinuz-$arch" "$inputs/busybox" "$inputs/virtio_blk.ko.xz"
done
```

The firmware names above are the tested Homebrew paths. On Linux supply the corresponding OVMF or AAVMF code and variable files. For the separate Linux build comparison, keep `scratch` and the verified inputs from the preceding step and run the following in Linux.

```sh
for arch in x86_64 arm64; do
    inputs="$scratch/$arch"
    for run in one two; do
        dest="$inputs/$run"
        mkdir -p "$dest/kernel"
        cp "$inputs/vmlinuz-$arch" "$dest/kernel/"
        BUSYBOX="$inputs/busybox" boot/scripts/build-initramfs.sh --arch "$arch" --output "$dest/archive.img"
        make -C boot vm rootfs ARCH="$arch" BUILD_DIR="$dest" VM_INITRAMFS="$dest/archive.img" \
            SYSTEMD_BOOT_X86="$inputs/loader.efi" SYSTEMD_BOOT_ARM="$inputs/loader.efi" BUSYBOX="$inputs/busybox"
    done
    for file in archive.img "phase-boot-$arch-vm.img" "rootfs/rootfs-$arch.sqfs"; do
        cmp "$inputs/one/$file" "$inputs/two/$file"
    done
done
```

## Remaining release gates

- The recovery-only VM inputs exclude Linux Rust helpers, kexec and fdtput. The normal `boot/Makefile:264-365` path requires target-compatible static binaries. Provision a real public trust anchor via `PHASE_ROOT_KEY`, supply `KEXEC_BIN` and ARM64 `FDTPUT_BIN` when needed, and qualify Linux guest networking, clock reliability, rollback protection, key rotation, actual handoff and recovery. The embedded placeholder is unchanged.
- No live DHT or mDNS, persistent cache, target rootfs execution, bounded workload, secure/measured boot, independent packet capture, Tor, anonymity or Tails-equivalent privacy qualification. A no-NIC seed boot cannot establish those properties. The recovery shell remains privileged.
- The six Linux comparisons show repeatability with fixed inputs and tool versions. Cross-toolchain reproducibility, the legacy Alpine/USB build and release signing remain open. No physical media, UTM, Parallels or native Apple Silicon boot was tested. Apple Silicon is VM-only.
