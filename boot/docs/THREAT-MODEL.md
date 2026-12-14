# Phase Boot Threat Model

**Scope** • December 2026 seed and Debian target, with the 2027 Verified Internet Boot profile.

The release profile requires matching client tools, provisioned keys and
services. An older lab seed can verify a manifest directly with its lab root.
It does not acquire signed discovery, delegated signing or a time quorum
simply by switching providers. See the [architecture](ARCHITECTURE.md).

## Table of Contents

1. [System Overview](#system-overview)
2. [Threat Actors](#threat-actors)
3. [Attack Vectors](#attack-vectors)
4. [Security Assumptions](#security-assumptions)
5. [Defense in Depth](#defense-in-depth)
6. [Known Limitations & Future Work](#known-limitations--future-work)
7. [Security Recommendations](#security-recommendations)

---

## System Overview

A network boot crosses three verification boundaries. First, the desktop
can authenticate a complete disk image before writing it. Next, firmware
can authenticate a signed seed. Finally, the running seed authenticates
the target. Failure at any required check must stop that path. A compromised
earlier stage can change the verifier for every later stage.

### Trust Boundary Diagram

```text
Desktop pin → signed image digest → inspected GPT disk → USB readback
UEFI db or shim trust → signed UKI → seed kernel, initramfs and policy
                                      │
    untrusted network                 │ seed trust anchors
    ├── time servers ────────────────→ pinned UTC keys and fresh nonces
    ├── DHT peers ───────────────────→ signed publisher pointer
    ├── manifest mirrors ────────────→ root → scoped release signature
    └── artifact mirrors ────────────→ signed sizes and SHA-256
                                      ↓
                         kernel policy → kexec → RAM-backed Debian
```

DNS, DHT transport peers, mirrors and stored bytes can all be hostile.
A valid HTTPS certificate alone cannot authorize an operating system.

## Threat Actors

### TA-1: Passive Network Attacker

**Capabilities**:
- Monitor network traffic (DHT queries, HTTP downloads)
- Collect peer IDs, IP addresses, download patterns
- Analyze manifest metadata

**Goals**:
- Deanonymization
- Usage pattern analysis
- Infrastructure mapping

**Impact**: **PRIVACY** - User tracking, network analysis

**Mitigations and residual exposure**

Private skips network setup and discovery. Connected discovery uses an
ephemeral identity. HTTPS protects paths and content in transit, while
observers can still correlate addresses, timing and transfer sizes.
DHT peers learn lookup keys, including channel and architecture. DHCP,
access points and remote services may retain their own logs.

### TA-2: Active Network Attacker (MITM)

**Capabilities**:
- DNS hijacking
- DHT poisoning (return malicious manifest URLs)
- MITM on HTTP connections
- Block legitimate bootstrap nodes

**Goals**:
- Serve malicious manifests
- Serve tampered artifacts
- Denial of service

**Mitigations and residual exposure**

Require authenticated Internet endpoints, verify manifest signatures and
check artifact size and hash before handoff. Attackers can still block
connections, delay time responses or replay unexpired signed releases.
An isolated lab may use local HTTP. That path exposes traffic to the LAN.

### TA-3: Malicious Bootstrap Node Operator

A peer can isolate a client, suppress records or return stale locations.
Pinning the publisher limits forged pointers. Bounded lookup and independent
HTTPS fallback limit stalls. Neither guarantees availability. An accepted
pointer only selects a candidate for independent verification.

### TA-4: Compromised Mirror Server

**Capabilities**:
- Serve malicious artifacts
- Selective targeting (based on IP/timing)
- Traffic analysis

**Goals**:
- Serve backdoored kernel/initramfs
- Fingerprint specific users

**Mitigations and residual exposure**

A mirror cannot replace both the manifest and its contents without a
trusted signing key. It can selectively withhold updates, track requests
or replay authentic bytes. Every alternate mirror faces the same checks.

### TA-5: Physical Access Attacker

**Capabilities**:
- Modify USB contents before first use
- Evil maid attack (modify USB while unattended)
- Cold boot attacks (if machine left running)
- USB firmware attacks (BadUSB)

**Goals**:
- Implant backdoors in initramfs/kernel
- Steal cached credentials
- Replace verification binaries

**Mitigations and residual exposure**

Keep physical custody of media and use a trusted firmware path. Verification
before a write detects a bad download. It does not detect subsequent media
replacement. A trusted UKI protects the embedded verifier at boot. A hostile
firmware, malicious USB controller, physical access to a recovery shell or
RAM extraction can still compromise a session.

### TA-6: Supply Chain Attacker

**Capabilities**:
- Compromise build infrastructure
- Sign malicious manifests with legitimate key
- Distribute backdoored Phase Boot images
- Compromise upstream dependencies (kernel, BusyBox)

**Goals**:
- Persistent infrastructure compromise
- Mass surveillance
- Targeted attacks

**Mitigations and residual exposure**

Pin dependencies and release inputs, compare independent builds, isolate
the offline root and limit delegated key scope and lifetime. A compromised
builder can still produce a malicious, correctly signed release. A compromised
root can authorize new keys until affected seeds are replaced.

## Attack Vectors

### AV-1: DHT Poisoning

Internet signed mode checks the requested record key, architecture, channel,
creation time, TTL and minimum generation. A pinned Ed25519 publisher signs
the canonical record without its signature, prefixed by `phase-dht-manifest-v1`
and LF. This binds the URL and publisher fingerprint. Unsigned URLs,
wrong-key records and expired pointers fail this policy. Legacy discovery
in a lab lacks this guarantee.

A suppressed record can force direct HTTPS failover. The replacement path
must still enforce manifest, generation, time and artifact checks. No
discovery response may install a new trust anchor.

### AV-2: Manifest Replay Attack

The seed enforces the following checks **fail-closed** on network boot
(`boot/initramfs/init:263-302` and `crates/plasm/src/bin/phase_verify.rs:337-352`).

| Input | Required condition |
| --- | --- |
| Seed time floor | `/etc/phase/not-before` must contain a decimal Unix timestamp `>= 1735689600` (2025-01-01 UTC). A missing, malformed or older floor blocks boot. |
| Guest RTC | Guest UTC must reach the seed floor. A supported interactive correction changes the Linux clock in RAM and the check runs again. |
| Signed `not_before` | When present, this must be a nonnegative integer timestamp at or before guest UTC. A future or malformed value blocks handoff. The release signer supplies it. |
| Signed `expires_at` | Required for network boot. Parse RFC 3339 and require `max(now, floor) < expires_at`. Equality is expired. The verifier's `--not-before` supplies this floor. The seed checks the signed start separately. |

**Signed UTC recovery in the Internet profile.** A valid RTC can satisfy
the floor without a network time request. To correct a slow clock the
seed first tries signed time. Each request to `/v1/time` uses
a fresh random nonce. The verifier checks the returned version, exact nonce,
pinned key fingerprint, Ed25519 signature over `phase-time-v1\n<epoch>\n<nonce>`
and time floor. The two-mirror profile requires **2-of-2** distinct hosts
agreeing within 60 seconds. It takes the earlier of the two samples.
A replay, duplicate host or missing response cannot establish quorum.
The single-source diagnostic path offers weaker assurance. Two hosts may
share infrastructure or a signing key. Independent operation matters.
A bad RTC can also prevent TLS validation before a reply arrives.

An interactive manual correction is a separate trust decision. If UTC
changes after signature verification, recheck the floor and the entire
manifest and delegation validity windows at the corrected time. In the
December seed, the late correction path at `boot/initramfs/init:288-300`
rechecks only the signed start. Qualify this case explicitly by advancing
the clock to expiry and requiring rejection before handoff.

**Rollback boundaries.** A RAM-only session forgets its highest accepted
version at reboot. The seed's time and generation floors and the signed
validity window bound replay. They cannot establish that a release is
the newest. An attacker can withhold newer releases or replay one still
inside the window. A manually corrected clock depends on the operator.
The desktop USB digest signature also carries no expiry or generation.

### AV-3: Artifact Tampering

`phase-verify` checks strict Ed25519 signatures over the SHA-256 of the
decoded signed payload, rejects weak keys and compares the complete signed
JSON object to the visible fields. Changing the outer URLs or hashes breaks
that binding. The positive manifest version, selected channel, architecture
and any configured minimum generation must match policy.

`phase-fetch` bounds the manifest and checks the exact signed byte count
and SHA-256 of each artifact before publication. A truncated kernel,
oversized initramfs or substituted SquashFS fails. The target SquashFS is
inside the authenticated initramfs. See `crates/plasm/src/bin/phase_fetch.rs:334-421`.

### AV-4: Signing Key Compromise

The delegated profile pins an offline root in the seed. Its signed
`phase-delegation-v1` document binds the release role, public key and
fingerprint, validity interval, channels and architectures. A mismatched,
expired or unauthorized delegation cannot validate a manifest. Only the
authorized release key can sign the corresponding payload. An attacker
with that key can still issue malicious releases within its scope.

Rotate by distributing a new root-signed delegation and fresh manifests.
An old authorization remains usable until its expiry or exclusion by a
trusted policy update. Revoking a root requires independently trusted new
media. Rotate the desktop USB pin by shipping a trusted Desktop update
before changing the USB signer. The Desktop signature check pins the
signer directly and does not consult a network delegation.

### AV-5: DNS Hijacking

Use HTTPS and certificate validation on Internet paths. Desktop restricts
requests to two compiled URLs and their sidecars, disables ambient proxies
and redirects, and accepts no user-provided credentials or locations.
Local discovery restricts dials and provider URLs to local policy. A DNS
failure can still cause denial of service.

### AV-6: Cache Poisoning (Local Mode)

The stock RAM-only boot path does not mount a durable version store.
Local mode alone creates no persistent rollback guarantee. The verifier's
`--check-version` can reject a lower generation against an existing
counter. `--update-version` can record an accepted version when explicitly
enabled (`crates/plasm/src/bin/phase_verify.rs:168-234`). A missing, deleted
or restored counter cannot prove freshness. Protect persistent state
against rollback and reverify cached artifacts before reuse.

### AV-7: Pre-Boot Attacks (Without Secure Boot)

**Attack Description**:
Attacker modifies bootloader or kernel before signature verification runs.

**Attack Flow**:
```
1. UEFI firmware loads BOOTX64.EFI from ESP
2. [WITHOUT SECURE BOOT] No signature verification
3. Attacker's modified bootloader executes
4. Bootloader loads attacker's kernel (bypasses phase-verify)
5. System compromised before any Phase Boot code runs
```

An attacker who replaces a loose seed initramfs can replace both the public
key and the verifier. Use a signed UKI and enforce Secure Boot across every
loader. Validate that firmware actually rejects an untrusted image and
that kernel lockdown accepts only authorized target kernels. See the
[owner and Debian shim paths](../../memory-bank/releases/boot/M7_docs_secureboot.md).

## Security Assumptions

Trusted components include the build and signing environment, the owner's
firmware configuration, the selected seed, trusted time sources and the
verification code. The network, mirror operators, any mutable ESP contents
and any cache are untrusted inputs. Signing cannot repair a compromised
root or establish that the platform itself is free from implants.

## Defense in Depth

### Desktop image and USB write

The release badge requires the pinned USB Ed25519 signature, a matching
streamed SHA-256 and structural inspection of the saved image. Each mirror
attempt is capped at 512 MiB plus bounded sidecars. A failed attempt
leaves the prior image intact. The writer rechecks the selected digest
and eligible drive, requires typed confirmation, requests one-shot elevation
and verifies readback. The macOS mounted-volume probe can detect denied
access before elevation. An unmounted device has no volume to probe and
raw device access can still fail. Readback cannot recover overwritten data.

### Wi-Fi credentials across kexec

The seed keeps `wpa.conf` under a private `/run/phase-wifi` directory with
mode `0600` on the file. It appends a locally generated compressed cpio
to the verified target initramfs in RAM. The credential file
`/etc/phase/wifi-handoff.conf` stays separate from the Internet profile's
public boot proof. Both local additions are outside the release signature.
The seed unlinks its staging copy. The target moves the file into private
tmpfs, reconnects and scrubs the configuration on the reconnect path
(`boot/initramfs/init:325-338` and `boot/initramfs/scripts/net-wifi.sh:311-322`).

Unlinking files cannot guarantee erasure of allocator pages, copies held
by the supplicant or unconsumed configuration after an interrupted handoff.
Never place credentials on the ESP, in kernel parameters, receipts or logs.
RAM-only operation limits persistence. It does not provide anonymity,
cold-boot protection or a guarantee against firmware writes.

### Compute consent

Private skips network discovery. Connected allows selected outbound work
and exposes that data to its recipient. Opt-In Contributor requires an
independent, revocable workload grant. Neither a connection nor a valid
receipt authorizes incoming execution. A receipt authenticates the recorded
result and signer without proving general computational correctness.

## Known Limitations & Future Work

### L-5: No Attestation or Transparency

A signer could serve different valid releases to different clients.
Independent manifest comparisons can reveal some divergence. A monitored,
append-only transparency log and hardware-backed attestation remain future
controls. The console's RAM handoff record is local evidence only.

## Security Recommendations

- **Users** should verify the image source, confirm the target disk, protect
  physical access and stop on unexpected clock, signature or lockdown failures.
- **Builders** should test altered manifests, expiry at equality, time
  disagreement, stale delegation, mismatched artifact lengths and hashes,
  loss of connectivity and unsigned EFI rejection.
- **Operators** should isolate signing roles, monitor expiry and mirror
  consistency, publish complete releases atomically and minimize request logs.
  Preserve a trusted recovery path before changing UEFI trust databases.
