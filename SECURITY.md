# Security Policy

Phase and LUCID handle local AI runtimes, peer-to-peer networking, and optional GPU/CPU sharing across machines you control—or, if you explicitly opt in, an open community pool. We take security pushback seriously, document our exact technical boundaries honestly, and welcome skeptical review and fixes from the open-source community.

---

## Supported Versions

| Version | Status | Security Fixes |
|---|---|---|
| **`v0.3.x`** (`v0.3.0`+) | Active stable release | Yes |
| `v0.2.x` | Previous stable | No — upgrade to `v0.3.0`+ |
| `v0.1.x` | Legacy | No — upgrade to `v0.3.0`+ |

---

## Reporting a Vulnerability (Private Disclosure & Escalation)

**Please do NOT open a public GitHub issue, PR, or discussion for an unpatched security vulnerability.**

### 1. How to Report
Use GitHub's **Private Vulnerability Reporting** on this repository:

> **[Report a vulnerability privately → `msitarzewski/phase/security/advisories/new`](https://github.com/msitarzewski/phase/security/advisories/new)**

Please include:
- Affected version (`lucidd --version` or LUCID Desktop → **Settings → About**) and platform (macOS / Windows / Linux).
- Mode involved (Local Only, Trusted Circle, Public Pool, Stateless Web Gateway, Cloud Relay, or Tor/TailsOS).
- Concrete reproduction steps, proof-of-concept, or affected `file:line`.
- Your assessment of impact (and suggested fix or patch, if you have one).
- *Reminder:* Never attach your `identity.key`, `tor-identity.key`, `control-*.token`, or private invite tokens.

### 2. Bug Bounty & Open-Source Policy
- **There is no cash bug bounty.** Phase is an independent open-source project (`Apache-2.0` substrate, `AGPL-3.0-or-later` LUCID).
- If you find a bug and want to help fix it, we warmly welcome coordinated patches inside the private advisory's temporary fork (or public PRs for non-sensitive hardening).
- With your permission, we will publicly credit you in the GitHub Security Advisory, `CHANGELOG`/release notes, and commit history once a fix ships.

### 3. Triage, Response & Disclosure Timeline
1. **Acknowledgement:** Within **72 hours** of submission.
2. **Triage & Severity Assessment:** Within **7 days** (reproduction, scope confirmation, severity classification, and whether a coordinated release is required).
3. **Fix & Verification:** Security fixes are developed in a private advisory fork with dedicated regression tests before release.
   - **Critical / High** (RCE, auth/isolation bypass, key theft, privilege escalation): target patch + release within **7–14 days**.
   - **Medium / Low** (DoS, metadata leakage, hardening gaps): target patch in the next scheduled release (typically **≤ 30 days**).
4. **Coordinated Disclosure:** We publish the GitHub Security Advisory (and CVE if applicable) once the patched release is live, following standard **90-day** responsible disclosure norms (or earlier by mutual agreement once fixed).
5. **Escalation:** If you do not receive an acknowledgement within 72 hours on a private advisory, you may ping `@msitarzewski` on a **non-sensitive** public issue titled `"Requesting review on private security advisory"` (without revealing any vulnerability details) to trigger immediate escalation.

---

## Defense-in-Depth & Security Engineering Controls

Every control below is enforced directly in code and verified in CI (`.github/workflows/security.yml` and `.github/workflows/release.yml`):

1. **Memory Safety & Dependency Gates:**
   - All workspace library crates and `apps/lucid-desktop/src-tauri` enforce `#![deny(unsafe_code)]`.
   - Every push, PR, and release runs `cargo audit` (both workspace and Desktop `Cargo.lock`) and `cargo deny` (advisories, bans, licenses, sources).
   - Unix core dumps are disabled (`RLIMIT_CORE = 0`), and LUCID Desktop refuses to run as `root`.
2. **Signed, Verifiable Distribution & Updates:**
   - **macOS (`aarch64`):** Signed with Apple `Developer ID Application` (Team ID `7JQGQ7CRH8`), hardened runtime, Apple-notarized and stapled locally via `scripts/sign-macos-release.sh` (zero Apple signing secrets stored in GitHub CI).
   - **Windows (`x86_64`):** Azure Artifact Signed (Authenticode + RFC 3161 timestamp) via GitHub OIDC.
   - **Fail-Closed Verification:** Every GitHub Release publishes a unified `SHA256SUMS.txt`. Both `lucidd update` and Desktop's **Settings → Software Updates** verify SHA-256 + OS signature/publisher pinning (`Team ID 7JQGQ7CRH8` on macOS; Authenticode + publisher pinning on Windows) and track stable `/releases/latest` only.
   - **Managed Runtimes & Curated Models:** Downloaded runtimes (`llama.cpp b12977`, optional portable Node.js `v24.23.0` LTS, LUMEN `sd-cli` across 3 distributions / 70 member digests) and one-click curated Starter Text/Vision & LUMEN image models enforce HTTPS origin/redirect allowlists, compile-time SHA-256 + GGUF/SafeTensors header validation, held advisory `.tmp` locks through atomic rename, and serialized post-import CID verification.
3. **Local Machine & Desktop Isolation:**
   - Loopback-only HTTP bind (`127.0.0.1` / `::1`) with DNS-rebinding `Host` header rejection (`403 Forbidden`).
   - Private `/api/lucid/*` control plane authenticated via constant-time verified `0600` Bearer tokens held strictly in Rust (never exposed to the Svelte WebView) with `Cache-Control: no-store`.
   - Separate minimal Tauri capability (`capabilities/monitor.json`) for the metadata-only Activity Monitor (zero prompts, replies, PeerIds, or IPs).
   - Remote tool calls are buffered until a verified Ed25519 `SignedReceipt` passes `ToolCallPolicy`; tools execute strictly client-side with per-action human approval cards, SSRF blocking on loopback/private IPs, canonicalized folder allowlists, `DOMPurify` + sandboxed `<iframe sandbox="">` (`default-src 'none'`) rendering, and RAM-only/disabled external MCP in Tor/TailsOS mode.
   - Per-worker cleared environments, fresh 256-bit `LLAMA_API_KEY` (never in `argv`), and cross-tenant KV-cache isolation (`--no-cache-prompt --cache-ram 0 --cache-reuse 0`).
4. **Network, Identity & Circle Boundaries:**
   - Persistent 32-byte Ed25519 keys stored atomically at `0600` (`phase-identity`); standalone Tor mode enforces a separate `tor-identity.key` and refuses clearnet key reuse.
   - Noise XX (TCP & Circuit Relay v2), TLS 1.3 (QUIC v1), and native zero-`unsafe` `--tor-socks5` (SOCKS5h remote DNS + v3 `.onion` relays).
   - `phase-manifest` and `phase-receipt` enforce `verify_strict` (weak-key rejection, `signer_pubkey` ↔ `PeerId` binding, 15-minute max TTL, 5-minute clock-skew window). The exact receipt wire format, signed bytes, binding checks, and test vector are specified in **[docs/RECEIPT-SPEC.md](docs/RECEIPT-SPEC.md)**.
   - Default-deny policy (`providing_enabled = false`, `authorized_submitters = []`, `share_images = false`, `share_wasm = false`) with 250 ms live revocation checks across active shard-RPC tunnels.
5. **Open Public Pool, Phase B4 Ephemeral Desktop Transport & Stateless Web Gateways (`v0.3.0`, Default-OFF):**
   - `public_consume_enabled` and `public_donate_enabled` are strictly `false` by default and independent from Trusted Circle sharing.
   - **Phase B4 Isolated Ephemeral Public Transport (Desktop & persistent daemons):** Persistent nodes isolate all Public Pool discovery (`phase-lucid-public-v1`), canary probes, chat, and public capability invocations onto a dedicated outbound-only in-memory `libp2p` swarm backed by a fresh `NodeIdentity::generate()` (zero disk writes, zero direct listeners, zero DHT/mDNS publication, automatic 30-minute idle rotation, `POST /api/lucid/public-identity/rotate`, self-PeerId exclusion, and strict fail-closed refusal without persistent-swarm fallback).
   - Strict 3-tier GPU preemption (`Local > Trusted Circle > Public Pool`) via `SlotQueue::acquire_preempting_public`.
   - Whole-model text-only isolation on public text routes (rejects tools, tool history, images, GPU sharding, blob pulls, and WASM; strips raw backend errors; separate `public_replay_cache`); Virtual Cluster Public Provider (`public_donate_cluster_models`) requires dual helper consent and warm-instance admission so strangers never reach helpers or trigger cold-load evictions.
   - Desktop attaches `X-Lucid-No-Public-Fallback: true` on all private Local / Trusted Circle chats and locks attachment-bearing chats (WAV/PDF) strictly private so private prompts, custom instructions, skills, or filenames can never spill over to strangers.
   - Persisted `Quarantined` reputation, CID-keyed canary probes with live-stream integrity revocation, reputation-first total-order ranking (`CandidateRankKey`), namespace-isolated relay rendezvous quotas, and `--web-gateway-listen` fail-closed enforcement (`--mode consume-only --ephemeral-identity`, isolated `0700` temp sidecars, SHA-256 CSP, global/per-IP connection & rate caps, SSRF-hardened opt-in web grounding + hop-0-only tab-ephemeral BYOK search keys, and a 3-provider privacy floor).

---

## Adversarial Review History (Transparent & Honest)

Before shipping `v0.2.0` and `v0.3.0`, we subjected the codebase—especially the authentication boundaries, updater/downloader pipelines, Trusted Circle / LUMEN / PLASM revocation paths, Capability Mesh & bridged studios, Phase B4 ephemeral public transport, multimodal chat attachment boundaries, and Web Chat Gateways—to **multi-round adversarial code review across three independent frontier model families** (Google Gemini / Antigravity, OpenAI Codex, and Anthropic Claude Opus), with every confirmed finding triaged, fixed, and locked behind failing-then-passing regression tests (**1,160+ passing automated tests** across workspace + Desktop + frontend).

Examples of real security and robustness bugs caught and fixed through those adversarial rounds (visible in git history across commits `8757081`, `ae74fd1`, `fd34cd1`, and `6fc0ffd`):
- Removing a relay-wide rendezvous lockout vector by enforcing per-namespace caps (`phase-lucid-public-v1` cannot starve Trusted Circle namespaces).
- Closing TOCTOU / partial-file windows in verified GGUF/SafeTensors downloads by holding advisory `.tmp` locks (`flock`) through atomic rename.
- Enforcing `X-Lucid-No-Public-Fallback: true` on private Desktop chats and isolating ephemeral/Tor identity sidecars into mode-`0700` temporary directories.
- Adding global (`256`) and per-IP (`8`) connection caps, 10-second header/body timeouts, idle LRU rate-limiter eviction, and a 3-provider privacy floor on the stateless Web Chat Gateway.
- Replacing a non-transitive pairwise peer-ranking comparator with a pure total-order `CandidateRankKey` and wiring live-stream integrity strikes to revoke canary qualification immediately.

> **Important honesty note:** Automated multi-model adversarial review is a powerful engineering discipline that caught dozens of real bugs before release, **not a substitute for an independent human third-party security audit**. Phase has not yet undergone a paid external human penetration test. We publish all source code, threat boundaries, and verification scripts openly so human researchers and skeptics can inspect, test, and help harden the system directly.

---

## Known Honest Limits (Out of Scope for False-Expectation Reports)

We explicitly document what Phase and LUCID do **not** guarantee today so nobody relies on unbuilt security properties:

- **Plaintext prompts at the serving peer:** Transport encryption (Noise/QUIC/Tor) hides your prompt from relays, ISPs, and network observers—*not* from the machine executing your inference. Keep sensitive prompts strictly local (`X-Lucid-Local-Only: true` or local models).
- **Receipts prove attribution, not enclave secrecy or model faithfulness:** A verified `SignedReceipt` proves which `PeerId` signed the exact output bytes for a `SignedManifest`, not that the remote machine ran unquantized weights inside a hardware TEE. See the Proven / Not Proven matrix in **[docs/RECEIPT-SPEC.md](docs/RECEIPT-SPEC.md#1-verification-matrix)**.
- **Trusted Circle GPU pooling carries SSH-equivalent peer trust:** Sharing raw GPU memory over `/phase/shard-rpc/*` is strictly for devices you own or people you deeply trust. Untrusted public GPU sharding remains fail-closed.
- **Network-layer IP correlation without Tor:** In `v0.3.0`, persistent Desktop nodes isolate Public Pool consumption onto a dedicated ephemeral libp2p transport swarm (Phase B4) so volunteer providers never see your Trusted Circle `PeerId`. However, relay operators and directly-dialed peers still observe your IP address on clearnet; use Tor (`--tor-socks5`) when IP-level anonymity is required. Both Desktop public-pool toggles remain strictly `false` by default.
- **DNS bootstrap without DNSSEC:** Default `TXT` lookups on `bootstrap.phasebased.net` pin each relay's `PeerId` in the multiaddr, but do not enforce DNSSEC. Pass `--no-default-bootstrap --relay-peer <multiaddr>` for strict out-of-band pinning.
- **In-memory short-lived replay cache & whole-file blob verification:** Job replay protection is process-local within the 15-minute manifest TTL, and large P2P blob transfers verify exact whole-file SHA-256 on completion (per-chunk Merkle proofs are planned, not yet shipped).

---

## Verify It Yourself

Anyone auditing a release or checkout can independently verify signatures, dependencies, and tests:

```bash
# 1. Verify release checksums against SHA256SUMS.txt
sha256sum -c --ignore-missing SHA256SUMS.txt   # Linux
shasum -a 256 -c --ignore-missing SHA256SUMS.txt  # macOS

# 2. Verify macOS Developer ID signature + stapled Apple notarization
codesign -dvvv --strict ~/Applications/LUCID.app
spctl --assess --verbose=4 ~/Applications/LUCID.app

# 3. Run dependency advisory, license, and source checks
cargo audit
cargo audit --file apps/lucid-desktop/src-tauri/Cargo.lock
cargo deny check --warn unmaintained

# 4. Run workspace & Desktop test suites
cargo test --workspace --locked
```

See also: [phasebased.net/security](https://phasebased.net/security.html) and [site/help/cryptography-and-receipts.md](site/help/cryptography-and-receipts.md).
