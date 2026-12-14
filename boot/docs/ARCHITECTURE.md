# Phase Boot Architecture

**2026-12 Bare-Metal Verified + 2027 Verified Internet Boot**

The December baseline reached a physical x86_64 UEFI console. The full
two-kernel flow ran under EDK2 on x86_64 and ARM64. The 2027 profile below
describes the integrated Internet release. It requires provisioned keys,
published mirrors and the matching seed, discovery tools and console.
A successful lab boot does not establish public mirror availability, native
Apple Silicon support or Secure Boot acceptance on a particular machine.

## Table of Contents

1. [Overview](#overview)
2. [Boot Flow Diagram](#boot-flow-diagram)
3. [Component Interactions](#component-interactions)
4. [Trust Chain](#trust-chain)
5. [Boot Modes](#boot-modes)
6. [Network Discovery Flow](#network-discovery-flow)
7. [Directory Structure](#directory-structure)

---

## Overview

Phase Boot uses two Linux systems. The small **seed** starts from removable
media, acquires a network connection and authenticates a target. The
**target** starts with a fresh kernel and runs Debian 13 from a read-only
SquashFS image. It keeps session state in RAM. The USB image, target
manifest and optional UEFI signature each authenticate different bytes.

## Boot Flow Diagram

```text
UEFI → systemd-boot on the GPT EFI System Partition
     → seed kernel + initramfs (or an authenticated UKI)
       ├─ Private → skip networking → bundled offline target or recovery
       └─ Local / Internet → wired DHCP or Wi-Fi TUI → DHCP
          → signed DHT pointer or HTTPS mirror failover (Internet)
          → phase-fetch manifest → check UTC and the embedded seed floor
          → phase-verify → phase-fetch artifacts
          → kexec → new kernel + verified target initramfs
          → Debian 13 SquashFS + writable RAM overlay
          → systemd → lucidd 0.3.8 → Live Phase Node Console TUI on tty1
```

The desktop writer operates before this flow. It never selects a drive or
authorizes a write on the basis of a network response. A failed seed
verification ends in recovery without executing the rejected target.

## Component Interactions

### Seed and network

The rootless USB builder places the UEFI loader, kernel, initramfs and
entries on a FAT32 ESP. The lab menu selects Local or Private. The Internet
profile adds an Internet entry. A signed UKI can also boot directly from
firmware. See [Secure Boot qualification](../../memory-bank/releases/boot/M7_docs_secureboot.md).

Seed `/init` parses mode, channel, no-write policy and console arguments.
It mounts `/run` and `/tmp` as tmpfs. Networked boots load drivers and try
Ethernet before offering the interactive Wi-Fi TUI on supported hardware.
The hardware profile includes firmware and different drivers from the VM
profile. Private skips discovery and network setup.

### Discovery Phase

`phase-discover` uses a fresh libp2p identity and queries Kademlia for a
manifest location. The release profile accepts publisher-signed pointers
and can use configured HTTPS mirrors when discovery fails. A lab operator
can specify a provider directly. See [network discovery](#network-discovery-flow).

### Verification Phase

`phase-fetch` downloads a bounded manifest into a private directory under
`/run`. The network path requires a provisioned `/etc/phase/root.pub` and
`/etc/phase/not-before`. The latter is a minimum Unix time, at least
`1735689600`. `phase-verify` checks the signature, equality of signed and
visible fields, channel, architecture, version and required expiry. The
seed also enforces the signed `not_before` start time when present.
The Internet profile can recover a slow clock using two nonce-bound signed
UTC replies. Interactive recovery changes guest UTC in RAM. See
[time and replay checks](THREAT-MODEL.md#av-2-manifest-replay-attack).

### Fetch Phase

Only after the manifest passes does `phase-fetch` try its artifact URLs.
Both the exact length and SHA-256 must match for the kernel and target
initramfs. The verified target initramfs contains `/target.squashfs`.
The boot pipeline uses the signed `boot.json` contract. The separate
provider and PHP manifest API remains compatible.

### Kexec Phase

The seed passes selected mode, channel, cache, no-write and console settings.
For Wi-Fi it appends a small local cpio archive **after** verifying the
target initramfs. The target moves the handoff to a private tmpfs directory,
reconnects, then removes the temporary configuration. The local addition
has a different trust boundary from the downloaded bytes.

The loader tries `kexec -l` and can use `kexec -s -l` for the kernel file
interface. Lockdown may reject a target that passed Phase verification.
A successful `kexec -e` produces a new kernel boot ID. The target mounts
the SquashFS through a read-only loop device, creates a tmpfs-backed
OverlayFS upper and work directory, moves the runtime mounts and switches
root into Debian systemd.

### Live Phase Node Console

Systemd runs `lucidd 0.3.8` as the unprivileged `lucid` user. Its control
interface is loopback-only and its state lives under `/run/lucid`.
The console reports connectivity and daemon status. Its local WASM check
runs the approved addition job and verifies the receipt for `17 + 25 = 42`.
A live chat check sends data to a remote service and reports the gateway's
verification result. The 2027 console reads `/run/phase-boot-proof.json`
for the manifest generation, signer fingerprint, artifact digests and time
source. It reports observed disk writes separately. Missing proof means
that evidence is unavailable.

## Trust Chain

| Boundary | Authority and checked bytes |
| --- | --- |
| Desktop → USB image | A build-pinned Phase Boot Ed25519 key authenticates the SHA-256 of the entire disk image. The writer separately validates the protective MBR, GPT header CRC32 and first ESP GUID, requires typed confirmation and hashes the written bytes. |
| Firmware → seed | With Secure Boot active, firmware or a trusted shim/loader verifies the signed UKI. It covers the stub, kernel, initramfs, OS metadata and embedded command line. Ordinary separate-file lab media lacks this coverage. |
| Publisher → seed | The DHT publisher authenticates a short-lived pointer. A mirror supplies bytes. Neither can replace the trusted manifest signer. |
| Root → release | An offline root can authorize a time-bounded release key scoped to channels and architectures. Direct-root verification remains a distinct lab path. |
| Manifest → target | The manifest binds the artifact sizes and hashes. The trusted seed creates the local Wi-Fi addition. Kernel lockdown independently checks the target kernel. |

### Desktop release contract

Set `PHASE_BOOT_RELEASE_ED25519_PUBKEY` at Desktop compile time to the
64 hex characters of the authorized USB signer's raw Ed25519 public key.
Verify its fingerprint through the release custodian independently of the
mirrors. Missing or malformed pins disable verified downloads. The
two fixed origins are `https://boot.phasebased.net` and
`https://eu.boot.phasebased.net`. Each attempt uses a single origin for
`/stable/x86_64/phase-boot-x86_64-usb.img` and its appended `.sha256` and
`.sig` sidecars. Redirects, ambient proxy settings and caller-supplied
URLs or keys are excluded.

Publish one SHA-256 digest, optionally followed by the exact image filename.
Sign the ASCII bytes `phase-boot-usb-v1`, a single LF and the 64 lowercase
digest characters without a trailing newline. The detached Ed25519 signature
can be raw, hex or standard Base64. Desktop streams at most 512 MiB, verifies
both checks, reopens and inspects the saved bytes, then renames the private
temporary file into `state_dir/boot-images/`. Local selections do not receive
the release badge. A valid signature alone supplies no release sequence.

## Boot Modes

Boot transport and compute consent have separate controls.

| Boot parameter | Seed behavior |
| --- | --- |
| `phase.mode=private` | Offline, no-write and no cache. Ignores bootstrap and provider settings. A recovery-only seed stays in recovery. Running Debian offline requires a bundled target. |
| `phase.mode=local` | Uses an explicit local provider or configured LAN bootstrap. Local-only transport blocks public referrals. Lab HTTP is confined to this policy. |
| `phase.mode=internet` | Uses public discovery and HTTPS. The 2027 release profile adds authenticated time, signed pointers, mirror retry and scoped release keys. |

**Private** keeps work local. **Connected** permits user-selected remote
chat or joining a Trusted Circle. **Opt-In Contributor** requires a
separate, revocable grant for approved workloads.
Joining a circle, booting online or consuming a job never enables serving.
The default daemon is consume-only. The 2027 circle contribution control
is scoped to trusted WASM work and grants no public pool access.

## Network Discovery Flow

### DHT Key Format

The key is `/phase/<channel>/<arch>/manifest`. Both `aarch64` and `arm64`
map to `arm64`. The client checks the returned record key, channel,
architecture, lifetime and URL policy. In signed mode it also checks the
publisher fingerprint, Ed25519 signature and minimum generation. A legacy
plain URL cannot satisfy signed mode.

### Discovery Process

1. Use the seed's configured bootstrap set and a bounded lookup deadline.
2. Try the accepted pointer or the configured Internet HTTPS fallback.
   Apply the same signature, scope and time checks to each candidate.
3. Retry alternate artifact locations only under the verified manifest's
   constraints. Exhaustion leaves the seed in recovery.
4. Keep Local and Private policy intact even if public mirrors are reachable.

## Directory Structure

| Source | Responsibility |
| --- | --- |
| `boot/scripts/build-usb-image.sh:120` and `boot/scripts/build-uki.sh:1` | GPT/ESP media and standalone UKI assembly |
| `boot/scripts/build-linux.sh:96` and `boot/scripts/build-initramfs.sh:179` | Target packaging, seed trust files and build-time floor |
| `boot/initramfs/init:27` and `boot/initramfs/scripts/net-wifi.sh:89` | PID 1 boot policy and private Wi-Fi configuration |
| `crates/plasm/src/bin/phase_discover.rs:1`, `phase_verify.rs:1` and `phase_fetch.rs:1` | Discovery, authentication and bounded fetch |
| `boot/scripts/switch-root.sh:9` and `boot/rootfs/etc/systemd/system/lucidd.service:5` | Read-only target, RAM overlay and daemon isolation |
| `boot/rootfs/usr/lib/phase/phase-console-tui.sh:1` | Local console |
| `apps/lucid-desktop/src-tauri/src/usb_boot.rs:1` | Desktop download, inspection and safe writing |

## Implementation Status

The [December qualification record](../../memory-bank/tasks/2026-12/261213_phase-boot-step3-kexec-uefi-dht.md)
describes the dual-architecture VM tests. A changed boot ID, verified
receipt and zero writes to the measured boot disk are separate observations.
They do not prove absence of all hardware writes. The Internet profile
must be tested with its release keys, live endpoints and chosen firmware.

## See Also

- [Threat model and residual risks](THREAT-MODEL.md)
- [Secure Boot build and enrollment](../../memory-bank/releases/boot/M7_docs_secureboot.md)
- [Troubleshooting](TROUBLESHOOTING.md)
- [Manifest schema](../schemas/manifest.schema.json)
