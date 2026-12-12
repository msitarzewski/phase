# Release: Phase Boot (USB → Discover → Verify → Fetch → kexec)

**Scope:** Bootable USB for x86_64 + ARM64 (generic UEFI). Apple Silicon via VM only.  
**Outcome:** Minimal seed OS that discovers a signed manifest over DHT/mDNS, fetches kernel+initramfs+rootfs by content hash, verifies, then `kexec`s into the target image. Modes: Internet, Local, Private.

## December 2026 renewal roadmap

**Status:** Accepted direction; parallel development track. The original November 2025 implementation and evidence are preserved. The offline seed passed limited VM and build checks. Full operating environment, hardware, distribution and privacy qualification remain open. No new release version has been assigned.

**Product:** Phase Boot is the portable, privacy-focused computing environment within **Safe. Open. Global compute.** It is not merely a bootstrap mechanism for GPU helpers. Use the same versioned, verified, headless-capable managed engine as LUCID, with the workload libraries for LUMEN and PLASM. Keep Boot separately focused and released within this monorepo for now; reconsider extraction only once reproducible build and dependency boundaries are stable.

**Planned experience policies** (not current mode claims):
- **Private:** independently qualified ephemeral sessions, local compute, read-only OS, no unintended persistent writes; Tor only where verified, with no accidental discovery/sharing outside the selected privacy policy.
- **Connected:** consume authorized compute without granting others access to the machine; provide clear remote-data visibility and trust disclosures.
- **Contributor:** explicit workload-specific, revocable resource opt-in; default off. Never infer consent from booting, joining the network or using compute.

Preserve and test the existing Internet/Local/Private boot contracts during migration. Optional encrypted persistence is a future qualified choice, not a default. Do not claim Tails-equivalent privacy or anonymity, and do not claim native Apple Silicon boot support; ARM64 Apple Silicon remains VM qualification unless separately proven.

### Renewal acceptance sequence

1. Inventory the existing `boot/Makefile`, `boot/initramfs/`, EFI, rootfs and artifact-provider contracts against current source, including `plasmd` systemd/boot integration and the `phase-discover`, `phase-verify`, `phase-fetch` helpers. Preserve old images and contracts; establish a reproducible clean build baseline without destructive disk writes. Completed on `feat/boot-renewal-baseline`: see [Phase Boot Renewal Inventory and Clean VM Baseline](./renewal-inventory.md) and [Compute Daemon Consolidation Inventory](./daemon-consolidation-inventory.md).
2. Qualify a supported modern Linux kernel, read-only OS, signed boot artifacts and update/recovery path. Keep artifact verification independent of discovery trust. Rebuild x86_64/ARM64 VM images and check QEMU/ARM64 VM first; then establish hardware/device matrix and supported USB media.
3. Integrate the versioned managed engine without competing compute identities or runtimes. Validate bounded local text, image and WASM workloads where hardware/backend coverage permits, and existing authorized network features without expanding their release security boundary. Legacy compute-serving entry-point retirement requires parity and migration; Boot provider and PHP contracts remain protected.
4. Independently verify privacy, persistence, network isolation, native operator consent, resource limits, failure handling and revocation. Treat signed receipts as provenance/transcript integrity, not proof of arbitrary remote computation correctness. No automatic contribution, public WASM dispatch or unqualified runtime provisioning.
5. Publish a separate Boot build/CI plan, supported-platform hardware matrix, updated threat model and operator runbook, reproducible signed release packages and claims review. Independent approval is required before any public release.

Do not interrupt the current LUCID distribution track for this renewal. Shared defects should be corrected once in the existing substrate/engine rather than forked. [Accepted architecture decision](../../decisions.md#2026-12-06-safe-open-global-compute-and-phase-boot-renewal).

### Step 2 progress (2026-12-12)

**Partial qualification.** The offline Private seed booted through EDK2 and direct kernel load on both QEMU x86_64 and ARM64. All four writable test disks retained their pre-boot SHA-256. Linux rebuilds reproduced the initramfs, FAT32 VM disk and separate SquashFS for both architectures. The host signed-pipeline harness passed all ten cases, and both Contract A tests passed.

The VM boots ended in recovery. Live signed network boot through kexec, the target OS, hardware, release trust provisioning and independent privacy checks remain open. See [Step 2 qualification, serial evidence and reproduction commands](./step2-qualification.md).

## Historical November 2025 milestones
- M1 — Boot Stub & Media Layout
- M2 — Network Bring-up & Discovery (mDNS + DHT)
- M3 — Verification & Fetch Pipeline (TUF-like, CAS cache)
- M4 — kexec Handoff & Modes (Internet/Local/Private)
- M5 — Packaging & VM Images (x86_64/arm64 USB, QCOW2/Parallels)
- M6 — Phase/Plasma Hello Job Path (post-boot WASM)
- M7 — Docs, Threat Model, and Secure Boot Options

**Release Owner:** Michael S.  
**Contributors:** Runtime (Plasm), Networking, Security/Signing, Docs.

## Definition of Done
- USB boots on x86_64 & ARM64 UEFI hardware, and inside Parallels/UTM/QEMU (for Apple Silicon).  
- Internet Mode: discovers manifest via DHT, downloads artifacts (HTTP/IPFS), verifies signatures+hashes, boots via kexec.  
- Local Mode: uses cache or LAN peers (mDNS).  
- Private Mode: no persistent writes; optional Tor; ephemeral identity.  
- Minimal WASM “hello job” runs post-boot through Plasm.
