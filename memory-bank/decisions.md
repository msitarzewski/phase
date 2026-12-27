# Architectural Decisions: Phase Open MVP + Phase Core + LUCID

**Last Updated**: 2026-12-08
**Version**: 0.8 (LUCID Public Access Waves 1–3, Total-Order Speed/RTT Elevation, Pooled GPU Telemetry, & Stateless Web Gateway)

---

## Decision Log Format

Each decision follows this template:

```markdown
### YYYY-MM-DD: Decision Title
**Status**: Proposed | Accepted | Deprecated | Superseded
**Context**: Why was this decision needed?
**Decision**: What was decided?
**Alternatives Considered**: What other options were evaluated?
**Consequences**: What are the positive and negative outcomes?
**References**: Links to related tasks, discussions, docs
```

---

## Decisions

### 2025-11-08: Use wasm3 for MVP, wasmtime for Production

**Status**: Accepted

**Context**:
Need a WASM runtime for executing user-submitted jobs. Requirements:
- Fast startup time (minimize overhead)
- Sandboxed execution (no host access)
- Rust bindings available
- Production-ready or clear migration path

**Decision**:
Use **wasm3** for MVP development, plan migration to **wasmtime** for production.

**Alternatives Considered**:
1. **wasmtime** (Bytecode Alliance)
   - ✅ Production-grade, JIT-compiled, fast execution
   - ✅ Full WASI support
   - ❌ Slower startup (10-100ms JIT compilation)
   - ❌ Higher memory overhead

2. **wasmer** (Wasmer Inc.)
   - ✅ JIT-compiled, fast execution
   - ✅ Good Rust bindings
   - ❌ Commercial backing (potential licensing concerns)
   - ❌ Similar startup overhead to wasmtime

3. **wasm3** (Interpreted)
   - ✅ Ultra-fast startup (<1ms)
   - ✅ Low memory overhead
   - ✅ Simple C API with Rust bindings
   - ❌ Slower execution (10-100x vs JIT)
   - ❌ Limited WASI support
   - ❌ Not actively maintained

**Consequences**:

*Positive*:
- Fast iteration during MVP (instant startup)
- Simple integration (minimal dependencies)
- Clear migration path (runtime abstraction)

*Negative*:
- Execution performance not representative of production
- Must plan wasmtime migration early
- May encounter limitations with complex WASM modules

**Migration Strategy**:
```rust
// Define trait for runtime abstraction
trait WasmRuntime {
    fn execute(&self, wasm_bytes: &[u8], args: &[&str]) -> Result<ExecutionResult>;
}

// MVP: wasm3 implementation
struct Wasm3Runtime { }
impl WasmRuntime for Wasm3Runtime { }

// Future: wasmtime implementation (same interface)
struct WasmtimeRuntime { }
impl WasmRuntime for WasmtimeRuntime { }
```

**References**: `memory-bank/techContext.md#WASM Runtime`

---

### 2025-11-08: Use libp2p for Peer-to-Peer Networking

**Status**: Accepted

**Context**:
Need decentralized peer discovery and encrypted communication. Requirements:
- Anonymous peer discovery (no central registry)
- NAT traversal (home routers, firewalls)
- Encrypted transport (privacy, security)
- Rust ecosystem compatibility

**Decision**:
Use **rust-libp2p** with Kademlia DHT for peer discovery and QUIC + Noise for transport.

**Alternatives Considered**:
1. **Custom TCP/UDP + DHT**
   - ✅ Full control, minimal dependencies
   - ❌ Enormous engineering effort
   - ❌ High risk of bugs (security, NAT traversal)
   - ❌ No community support

2. **ZeroMQ**
   - ✅ Simple API, good performance
   - ❌ No built-in DHT or peer discovery
   - ❌ Requires central broker (defeats decentralization)

3. **gRPC**
   - ✅ Well-supported, good tooling
   - ❌ Centralized (requires known server addresses)
   - ❌ Not designed for P2P

4. **libp2p** (IPFS, Filecoin)
   - ✅ Battle-tested in production (IPFS, Filecoin, Polkadot)
   - ✅ Built-in DHT (Kademlia), NAT traversal, encryption
   - ✅ Modular design (swap transports, protocols)
   - ✅ Active development (Protocol Labs)
   - ❌ Larger dependency footprint
   - ❌ Steeper learning curve

**Consequences**:

*Positive*:
- Proven technology (IPFS runs on millions of nodes)
- Handles NAT traversal automatically (relay, autonat)
- Encrypted by default (Noise protocol)
- Modular (can swap Kademlia for other discovery later)

*Negative*:
- Heavier dependency tree (increases binary size)
- Complexity (may be overkill for simple use cases)
- Learning curve (libp2p abstractions)

**References**: `memory-bank/systemPatterns.md#Peer Discovery Pattern`

---

### 2025-11-08: JSON for Manifests and Receipts

**Status**: Accepted

**Context**:
Need serialization format for job manifests and execution receipts. Requirements:
- Human-readable (easy debugging)
- Schema validation (prevent malformed input)
- Cross-language support (Rust, PHP, future SDKs)
- Compact enough for network transmission

**Decision**:
Use **JSON** with JSON Schema validation for both manifests and receipts.

**Alternatives Considered**:
1. **Protocol Buffers (protobuf)**
   - ✅ Compact binary format
   - ✅ Schema enforcement
   - ✅ Cross-language support
   - ❌ Not human-readable (harder debugging)
   - ❌ Requires code generation

2. **MessagePack**
   - ✅ Compact binary format
   - ✅ JSON-compatible
   - ❌ Less tooling support
   - ❌ Not human-readable

3. **CBOR**
   - ✅ Compact, standardized (RFC 8949)
   - ✅ JSON-compatible
   - ❌ Less common (smaller ecosystem)
   - ❌ Not human-readable

4. **JSON**
   - ✅ Human-readable (easy debugging)
   - ✅ Universal support (all languages, tools)
   - ✅ JSON Schema for validation
   - ❌ Larger size (vs binary formats)
   - ❌ No native date/binary types

**Consequences**:

*Positive*:
- Easy to debug (cat manifest.json, curl receipts)
- Wide tooling (jq, JSON Schema validators)
- Cross-language compatibility (PHP, Swift, TypeScript)
- No code generation required

*Negative*:
- Slightly larger payloads (vs protobuf/msgpack)
- No built-in binary support (must base64 encode)

**Future Migration Path**:
If network efficiency becomes critical, add binary encoding as optional transport format while keeping JSON as canonical representation.

**References**: `memory-bank/systemPatterns.md#Data Flow Patterns`

---

### 2025-11-08: Ed25519 for Receipt Signatures

**Status**: Accepted

**Context**:
Need cryptographic signatures for execution receipts. Requirements:
- Fast signing and verification
- Small signature size (network efficiency)
- Widely supported libraries
- No patent/licensing issues

**Decision**:
Use **Ed25519** (edwards25519 curve) for all receipt signatures.

**Alternatives Considered**:
1. **RSA-2048**
   - ✅ Widely supported, mature
   - ❌ Large signatures (256 bytes)
   - ❌ Slow signing/verification
   - ❌ Vulnerable to timing attacks

2. **ECDSA (secp256k1 / secp256r1)**
   - ✅ Smaller signatures than RSA (64 bytes)
   - ✅ Widely used (Bitcoin, Ethereum)
   - ❌ Slower than Ed25519
   - ❌ More complex implementation
   - ❌ Vulnerable to nonce reuse

3. **Ed25519**
   - ✅ Fast signing/verification
   - ✅ Small signatures (64 bytes)
   - ✅ No nonce reuse vulnerability
   - ✅ Excellent Rust support (ed25519-dalek)
   - ✅ Single-party signing (no aggregation needed for MVP)

**Consequences**:

*Positive*:
- Fast verification on client side (PHP, Swift)
- Small signature overhead (64 bytes)
- Deterministic signing (no RNG required)
- Well-supported (libsodium, ed25519-dalek)

*Negative*:
- Not compatible with existing RSA/ECDSA infrastructure
- Single-party only (no threshold signatures without extensions)

**Implementation**:
```rust
use ed25519_dalek::{Keypair, Signature, Signer, Verifier};

// Node signs receipt
let signature: Signature = node_keypair.sign(&receipt_bytes);

// Client verifies receipt
node_public_key.verify(&receipt_bytes, &signature)?;
```

**References**: `memory-bank/projectRules.md#Cryptography`

---

### 2025-11-08: PHP for Initial Client SDK

**Status**: Accepted

**Context**:
Need client SDK for job submission. Requirements:
- Target audience familiarity (web developers)
- Rapid prototyping capability
- Broad adoption (server-side scripting)
- Cross-platform compatibility

**Decision**:
Build **PHP SDK** first (PHP 8.1+), followed by Swift, TypeScript, Python in later phases.

**Alternatives Considered**:
1. **Python**
   - ✅ Popular for data science, scripting
   - ✅ Excellent async support (asyncio)
   - ❌ Less common for web backends (vs PHP)

2. **TypeScript/JavaScript**
   - ✅ Universal (browser + Node.js)
   - ✅ Great async support (promises, async/await)
   - ❌ Fragmented ecosystem (npm, browser, Deno)

3. **Swift**
   - ✅ Target platform (macOS, iOS)
   - ✅ Native performance
   - ❌ Smaller audience than PHP
   - ❌ Server-side Swift less mature

4. **PHP**
   - ✅ Massive adoption (WordPress, Laravel, Symfony)
   - ✅ Simple syntax (low barrier to entry)
   - ✅ Server-side scripting (common use case)
   - ✅ Good crypto support (libsodium extension)
   - ❌ Less async support (until fibers/Swoole)

**Consequences**:

*Positive*:
- Wide potential user base (WordPress, Laravel devs)
- Simple API design (synchronous by default)
- Easy cross-platform testing (macOS, Linux, Windows)

*Negative*:
- Async support requires Swoole or ReactPHP (added complexity)
- Less "cool factor" than Rust/Go/TypeScript

**Roadmap**:
1. **Phase 1 (MVP)**: PHP SDK (local + remote execution)
2. **Phase 2**: Swift SDK (iOS/macOS native)
3. **Phase 3**: TypeScript SDK (web + Node.js)
4. **Phase 4**: Python SDK (data science workflows)

**References**: `memory-bank/techContext.md#PHP Client SDK`

---

### 2025-11-08: cargo-deb for Debian Packaging

**Status**: Accepted

**Context**:
Need distribution format for plasm daemon on Ubuntu targets. Requirements:
- Native package manager integration (apt)
- systemd service lifecycle
- Clean installation and removal
- Easy cross-compilation

**Decision**:
Use **cargo-deb** to generate `.deb` packages for Ubuntu x86_64.

**Alternatives Considered**:
1. **Static binary tarball**
   - ✅ Simple, universal
   - ❌ No package manager integration
   - ❌ Manual systemd setup
   - ❌ No automatic dependency resolution

2. **Docker container**
   - ✅ Portable, self-contained
   - ❌ Heavier runtime (Docker daemon required)
   - ❌ Not native systemd integration
   - ❌ Complicates peer discovery (networking)

3. **Snap package**
   - ✅ Modern Ubuntu packaging
   - ✅ Auto-updates
   - ❌ Sandboxing complications (network, filesystem)
   - ❌ Slower startup

4. **cargo-deb**
   - ✅ Native `.deb` format (apt integration)
   - ✅ systemd service included
   - ✅ Dependency management
   - ✅ Simple configuration (Cargo.toml)
   - ❌ Debian/Ubuntu only (no RPM)

**Consequences**:

*Positive*:
- Clean installation: `sudo dpkg -i plasm.deb`
- Automatic systemd integration
- Dependency resolution (libc, systemd)
- Familiar to Ubuntu/Debian users

*Negative*:
- Limited to Debian-based distros (no RHEL/Fedora)
- Requires separate packaging for other distros

**Future Expansion**:
- **RPM** (RHEL/Fedora): cargo-generate-rpm
- **Homebrew** (macOS): formula for `brew install plasm`
- **AUR** (Arch Linux): PKGBUILD script

**References**: `memory-bank/techContext.md#Build & Deployment`

---

### 2025-11-08: No Commercial Code in Open Repository

**Status**: Accepted

**Context**:
Phase has two layers:
1. **Phase Open**: Free, open-source protocol and runtime
2. **PhaseBased**: Commercial orchestration, SLAs, billing (future)

**Decision**:
This repository (`phase`) contains **only** the open protocol and runtime. Commercial features (SLAs, billing, orchestration) will live in separate repositories.

**Consequences**:

*Positive*:
- Clear separation of concerns
- Open-source community can contribute without commercial concerns
- License clarity (Apache 2.0 for open layer)
- No "bait and switch" (open core stays open)

*Negative*:
- Duplication possible (shared code must be extracted to libraries)
- Integration testing across repos more complex

**Governance**:
- Open layer: Community-driven, Apache 2.0
- Commercial layer: PhaseBased-owned, proprietary (separate repo, license)

**References**: `memory-bank/projectbrief.md#Constraints`

---

### 2026-05-20: Library Extraction Architecture and Dual Licensing

**Status**: Accepted

**Context**:
The November 2025 MVP shipped as a single `daemon/` crate. The LUCID
inference flagship needs the same libp2p substrate, the same Ed25519 identity,
the same signed-manifest/receipt envelopes — but with a completely different
workload (GPU inference instead of WASM). Continuing as one crate would have
forced LUCID into either monkey-patching daemon internals or duplicating ~5k
lines of working substrate. The Phase mission also requires that anyone — including
parties hostile to one another — can build on the protocol without legal
friction, while preventing the flagship application from being forked closed.

**Decision**:
Refactor `daemon/` in place into seven publishable Rust library crates under
a single Cargo workspace, with split licensing:

- **Apache-2.0** for the substrate (`phase-identity`, `phase-net`,
  `phase-manifest`, `phase-receipt`, `phase-protocol`,
  `phase-artifact-server`) and for the reference WASM node `plasm`.
  Permissive license so any organization — corporate, governmental, hostile-to-each-other —
  can build on the substrate.
- **AGPL-3.0-or-later** for the flagship inference daemon `lucidd`. Strong
  copyleft so the public-good inference network cannot be forked into a
  proprietary closed service.

Crate boundaries follow the dep graph:

```
phase-identity   ← leaf, no deps
phase-net        ← phase-identity
phase-manifest   ← phase-identity
phase-receipt    ← phase-identity
phase-protocol   ← phase-manifest, phase-receipt
phase-artifact-server ← phase-manifest, phase-net
plasm            ← phase-net, phase-identity, phase-manifest, phase-receipt, phase-protocol
lucidd           ← phase-protocol, phase-identity, phase-manifest, phase-receipt
```

No upward references. Build order is top to bottom.

**Alternatives Considered**:
1. **Single crate, internal modules** — keeps the monorepo shape but blocks
   LUCID from depending on stable interfaces without taking a dep on every
   plasm-specific type. Rejected.
2. **Two crates: `phase-core` mega-crate + `plasm` binary** — simpler dep
   tree but conflates concerns. A consumer who only wants signed manifests
   shouldn't have to pull libp2p. Rejected.
3. **All Apache-2.0** — maximally permissive but lets a well-funded actor
   fork LUCID into a closed inference product. Rejected as antithetical to
   the mission.
4. **All AGPL-3.0** — maximally protective but creates legal friction for
   protocol adopters, including governments and corporates whose legal
   review of AGPL is slow or hostile. Rejected for the substrate.

**Consequences**:

*Positive*:
- LUCID can depend on stable, versioned interfaces.
- Substrate crates are independently publishable on crates.io.
- License split matches the mission: substrate is adoptable everywhere; the
  flagship application is protected from closed forks.
- Future Phase nodes (phase-render, phase-science) just add another crate
  next to plasm and lucidd.

*Negative*:
- Cargo workspace plumbing across eight crates is more overhead than a single
  crate.
- Dual-license boundary requires every contributor to understand which crate
  they're modifying.
- Sequential crates.io publication required (phase-identity first, then
  fan out).

**References**:
- `memory-bank/releases/phase-core/index.yaml`
- `memory-bank/MISSION.md`
- M7 task: `memory-bank/tasks/2026-05/`

---

### 2026-05-22: Streaming Worker Trait with Commitment-Accumulator Signing

**Status**: Accepted

**Context**:
The original `daemon/` ExecutionHandler signed a single receipt at the end of
each job. That shape works for one-shot WASM execution, where the result is
a small `JobResult` blob produced atomically. It does not work for inference,
where output is a token stream that may run for minutes, where the client
needs to see tokens as they arrive (Ollama SSE), and where the receipt must
still cryptographically commit to the full output that was actually produced
— including the case where the stream was cancelled partway through.

**Decision**:

The `Worker` trait in `phase-protocol` returns a streaming handle, not a
finished result:

```rust
async fn execute(
    &self,
    job: SignedManifest<JobSpec>,
) -> Result<(JobHandle, JobStream), WorkerError>;
```

`JobStream` is an `impl Stream<Item = JobChunk>`. The signed receipt is
produced at stream-close time by a **commitment accumulator**: each chunk is
hashed into a running SHA-256 state, the final state is the chunk-tree root,
and the `SignedReceipt<JobResult>` signs `(job_id, chunk_count, chunk_tree_root,
exit_code, wall_time_ms, completed_at)`. Cancellation produces a receipt
covering the chunks actually delivered.

`DynWorker` is the object-safe shim — it boxes the future so we can store
`Arc<dyn DynWorker>` in dispatch tables and the `phase-net` swarm.

**Alternatives Considered**:
1. **Sign the full output buffer at end** — works for short outputs but
   requires buffering an entire inference response. Memory-prohibitive for
   long generations and breaks the streaming contract clients expect.
   Rejected.
2. **Sign every chunk individually** — gives per-chunk verifiability but
   multiplies Ed25519 cost by chunk count (a 1k-token response would sign
   1k times) and produces a receipt graph instead of a single receipt.
   Rejected as overhead-prohibitive for v0.1.
3. **No receipt for streamed jobs** — simplest but breaks the protocol's
   core guarantee that every result is verifiable. Rejected.

**Consequences**:

*Positive*:
- One Ed25519 signature per job regardless of output length.
- Cryptographic commitment to actual delivered chunks, including the
  cancelled-stream case.
- Same trait shape works for WASM (single-chunk stream) and inference
  (many-chunk stream). Plasm's `WasmtimeWorker` emits one chunk and closes;
  LUCID's `LlamaCppWorker` emits chunks per token.
- Trait shape validated against a fake streaming worker and a real Ollama
  client before any extraction began — design wasn't speculative.

*Negative*:
- More moving parts than a one-shot worker. `JobHandle` carries cancellation
  state; `JobStream` is `Send + 'static`-bound.
- Verifiers must reconstruct the chunk tree to verify, requiring chunk
  ordering to be deterministic.
- `Pin<Box<dyn Future<Output = ...> + Send + '_>>` in `DynWorker` is the
  textbook "very complex type" pattern; suppressed with a targeted
  `#[allow(clippy::type_complexity)]` and a comment explaining the trade-off.

**References**:
- `crates/phase-protocol/src/worker.rs`
- `crates/phase-receipt/src/receipt.rs` (commitment accumulator)
- Pre-M4 validation: `tasks/Design streaming Worker trait` + `tasks/Validate Worker trait against fake streaming worker + real Ollama client`

---

### 2026-05-26: PHP SDK Dual-Format Signing Migration

**Status**: Accepted

**Context**:
The November 2025 MVP signed receipts with a legacy SHA-256 over
`version|module_hash|exit_code|wall_time_ms|timestamp`. M5 introduced
canonical signing — Ed25519 over `"phase-receipt:v1:" + canonical_json(...)` —
where the canonical JSON covers `{completed_at, job_id, result,
schema_version}`. Existing deployments using the November MVP receipts
must continue to verify. New clients (post-M7) emit the canonical format.

**Decision**:

The PHP SDK's `Crypto::verifyReceipt()` and `Receipt::canonicalBytes()`
auto-detect which format a receipt uses and verify accordingly:

1. If the receipt JSON contains a `schema_version` field, verify against
   `"phase-receipt:v1:" + canonical_json({completed_at, job_id, result,
   schema_version})`.
2. Otherwise, fall back to the legacy SHA-256 over
   `version|module_hash|exit_code|wall_time_ms|timestamp`.

Both code paths live in `php-sdk/src/Crypto.php` and `php-sdk/src/Receipt.php`.
No flag, no environment variable — the format is detected from the receipt
itself. New Plasm receipts and all LUCID receipts use the v1 format.

**Alternatives Considered**:
1. **Hard break, v1 only** — cleanest code but breaks every November MVP
   deployment that still trusts a node's pre-M7 receipts. Rejected.
2. **Configurable verifier mode** — explicit but pushes complexity onto
   integrators who shouldn't have to know about the protocol version.
   Rejected.
3. **Wrap legacy receipts in a v1 envelope on the node side** — moves the
   compatibility burden server-side but means the Rust daemon has to know
   about historic receipt shapes forever. Rejected; the PHP SDK is the
   right place for this since it owns the verifier.

**Consequences**:

*Positive*:
- Existing PHP integrations keep working without code changes.
- Test fixtures from the November MVP still verify.
- Future schema versions can be added by extending the detection branch.

*Negative*:
- The SDK carries two verification code paths until legacy receipts are
  fully aged out (no fixed sunset date).
- New SDK adopters see both formats in the test suite and must understand
  the migration story.

**References**:
- `php-sdk/src/Crypto.php`
- `php-sdk/src/Receipt.php`
- `examples/php_compat_receipt_check.php`

---

### 2026-05-27: Peer-Relay is Batch (not Streaming) in v0.1

**Status**: Accepted (v0.1 scope decision; v0.2 will revisit)

**Context**:
LUCID's local-or-DHT router needs a way for Node B (no model loaded) to ask Node A (model loaded) to execute an inference job and stream results back. The Worker trait is natively streaming via `JobStream`. The question is whether the peer-to-peer transport over libp2p should also stream tokens, or batch them.

**Decision**:
For v0.1, the peer relay (`/phase/job-relay/1.0.0`) is **batch**: the serving peer drains its local JobStream to completion, then ships the whole `Vec<JobEvent>` as a single CBOR-encoded response. The requesting peer decodes the vector and synthesizes a JobStream that yields the events in order.

**Alternatives Considered**:
1. **Token streaming via libp2p substream** — natural fit but libp2p's `request_response` is request-then-response; achieving true streaming requires either a custom NetworkBehaviour or chained protocol messages. Doable but a multi-week design exercise.
2. **Batch (chosen)** — accepts that routed inference has worse first-token latency in exchange for shipping the protocol now. The protocol shape is correct; only the wire format changes when streaming lands in v0.2.
3. **Out-of-band streaming over a side channel (HTTP/QUIC direct between peers)** — defeats the libp2p NAT-traversal story.

**Consequences**:
- Positive: ships in a single session; protocol shape proven end-to-end; receipts and commitments work identically.
- Negative: peer-routed inference has multi-second first-token latency at minimum (full generation time + one round trip). Document expectation up front; users with TTFT-sensitive workloads use `X-Lucid-Local-Only`.
- v0.2 streaming is a wire-format change, not a protocol redesign — `JobEvent` framing stays the same, only the substream pattern changes.

**References**:
- `crates/lucidd/src/router.rs`
- `crates/phase-net/src/protocol.rs` (`JobRelayRequest`, `JobRelayResponse`)
- `crates/phase-net/src/discovery.rs` (`/phase/job-relay/1.0.0` behaviour wiring)

---

### 2026-05-27: Model Registry Advertisement Schema and TTL Refresh

**Status**: Accepted

**Context**:
LUCID's router needs a way to find which peers have a given model loaded. Phase has a DHT (Kademlia via phase-net); the question is how to schematize the records, how to sign them, and how long they live.

**Decision**:
**`SignedModelAdvertisement`** records, bincode-encoded, keyed at `b"phase/model/" || model_cid` (44 bytes total). Each record carries `(schema_version, ModelCapabilities, pubkey, signature)` where the signature is Ed25519 over a canonical bincode encoding of everything except the signature itself. `ADVERTISEMENT_TTL = 15 minutes`; `TTL_REFRESH_INTERVAL = 5 minutes` — a per-CID background task re-publishes the record every 5 minutes while the model stays loaded.

`ModelCapabilities` is intentionally workload-narrow: `model_id` (human-readable string), `model_cid` ([u8; 32] SHA-256 of GGUF), `quantization` (e.g. "Q4_K_M"), `context_length`, `max_concurrent`, `backend` ("llama.cpp" | "mlx"), `advertised_at`, `valid_until`. **Network-condition fields (latency, bandwidth) intentionally do NOT live here** — those live in `PeerCapabilities` (phase-net), workload-agnostic.

**Alternatives Considered**:
1. **JSON-encoded records** — human-debuggable but ~2x larger over the DHT.
2. **Single periodic broadcast instead of per-CID TTL refresh** — simpler but stale records linger longer when a peer goes offline.
3. **Bundling model advertisements with PeerCapabilities** — would couple workload to substrate; rejected per MISSION.md's "substrate first" principle.

**Consequences**:
- Positive: lookup is O(1) DHT query; tampering is detectable via Ed25519; cross-restart continuity via persistent identity from phase-identity.
- Negative: peers that drop offline ungracefully leave stale records for up to 15 minutes. Acceptable for v0.1; M5 router falls back to next peer if relay fails.
- Cross-peer `model_id → model_cid` index is NOT built — `find_peers_by_model_id` only resolves names this node has loaded locally. Cross-peer name registry is a v0.2 polish target.

**References**:
- `crates/lucidd/src/registry.rs`
- `crates/lucidd/src/dht_transport.rs`

---

### 2026-05-28: Bootstrap Peers Wired via CLI / Config (Not DNS — Yet)

**Status**: Accepted (v0.2 substrate prep). DNS-based bootstrap deferred to a follow-up sprint.

**Context**:
mDNS handles peer discovery on a LAN. For WAN discovery (the actual "anyone can find anyone" story from MISSION.md) peers need *some* way to find their first hop. The `phase-net::DiscoveryConfig::bootstrap_peers` field existed since November 2025 but was a no-op — it parsed the multiaddr, logged it, and never actually dialed.

**Decision**:
Wire the existing field so each entry in `bootstrap_peers` actually (a) parses as a multiaddr with a `/p2p/<peer-id>` tail, (b) adds the address to Kademlia's routing table, (c) queues a `swarm.dial(...)`. Expose this through lucidd via repeatable `--bootstrap-peer <multiaddr>`. **No DNS lookup in v0.2 substrate prep.**

**Alternatives Considered**:
1. **DNS-based seeds at `bootstrap.phasebased.net`** (Bitcoin Core pattern) — the right long-term answer, but requires owning DNS records, picking a TXT format, and writing the DNS-resolution code path. Bigger scope; deferred.
2. **Hardcoded foundation peer-ids in the binary** — embed N peer-ids in the lucidd source. Operationally brittle (releases needed to add/remove relays) and centralizes trust in the build pipeline. Rejected.
3. **libp2p Rendezvous Protocol** — proper service discovery, but requires the server side (`rendezvous::server::Behaviour`) to be wired into phase-net's `NetworkBehaviour`. Real v0.2 engineering work. Will be done — but the simpler `--bootstrap-peer` path unblocks today.

**Consequences**:
- Positive: minimum viable WAN bootstrap, works today, simple to reason about.
- Negative: relay rotation requires consumers to update their config file or CLI flags. Acceptable for the v0.1.1 audience (technical contributors).
- DNS-based seeds remain a clear v0.2 milestone — the wire-up here is *additive*, not a replacement.

**References**:
- `crates/phase-net/src/discovery.rs` (bootstrap-peer wire-up)
- `crates/lucidd/src/main.rs` (CLI flag + `DiscoveryConfig` passthrough)
- First foundation relay coordinates in `activeContext.md`

---

### 2026-05-28: Persistent Identity by Default, User-Level systemd for Relays

**Status**: Accepted

**Context**:
Two operational sub-decisions landed in the same session:

(a) `lucidd/main.rs` was calling `NodeIdentity::generate()` every startup (fresh ephemeral keypair), so every restart produced a new peer-id. That's incompatible with "be a bootstrap peer" because the peer-id is encoded in the multiaddr other nodes use to dial you.

(b) Standing up lucidd as a long-running service required a process supervisor. `nohup` survives the launching shell but not reboot; raw cron-on-reboot lacks logging and restart-on-failure.

**Decision**:
(a) `NodeIdentity::load_or_create(path)` with `default_identity_path()` (platform-aware: `~/.config/phase/identity.key` on Linux). `--identity-path <path>` overrides. `phase-identity` already had `load_or_create`; main.rs just needed to use it.

(b) **User-level systemd service** (`~/.config/systemd/user/lucidd-relay.service`, `WantedBy=default.target`). Combined with `loginctl enable-linger <user>`, the service starts at boot and survives logout — without ever needing root privileges to install. The unit file ships in the repo at `crates/lucidd/systemd/lucidd-relay.service`.

**Alternatives Considered**:
- **System-level service at `/etc/systemd/system/`** — standard pattern, but requires sudo for installation, places lucidd in the root-owned filesystem, and bleeds permission concerns into the operator setup story. Rejected for v0.2 prep; will reconsider when running on dedicated VPSes where the user IS root.
- **Manual `nohup`** — adequate for one demo, brittle for any persistent role. Rejected.
- **Docker container** — adds a runtime dependency. Lucidd is a single static-ish ELF binary; the simplest deployment is `install -m 0755 lucidd ~/bin/lucidd` + a systemd unit. Future packaged release may use systemd-nspawn or similar; not now.

**Consequences**:
- Positive: relay node restarts cleanly, journals to systemd-journald, survives logout, fits the homelab-operator pattern that the early-adopter audience already knows.
- Negative: relay operators need to know that `loginctl enable-linger <user>` is a one-time sudo step. Documented in the unit file and the dist README.
- User-level services have weaker security-hardening options than system-level (no `User=`, no `PrivateNetwork=`, etc.). Acceptable v0.2 trade-off; revisited when the foundation operates on cloud VPSes.

**References**:
- `crates/lucidd/systemd/lucidd-relay.service`
- `crates/lucidd/src/main.rs` (identity path resolution)
- `crates/phase-identity/src/keypair.rs` (`load_or_create` was there since M3)

---

### 2026-05-27: Auto-Pause Policy is Declarative TOML + Pause-Not-Deprioritize

**Status**: Accepted

**Context**:
LUCID operators need granular control over *when* this node serves inference for peers — battery state, thermals, time-of-day, manual override. Two design axes mattered: (a) what's the policy surface (UI slider vs config file vs code) and (b) what's the behavior when conditions degrade (deprioritize via DHT signal vs auto-pause locally).

**Decision**:
**Declarative `lucid-policy.toml`** at the OS-standard config dir (`~/.config/lucidd/policy.toml` on Linux). Operator edits the file; lucidd reloads via `notify` filesystem watch + SIGHUP. No UI in v0.1.

**Pause, not deprioritize**: when conditions degrade (battery, thermal, manual), the node *refuses* to serve peer requests (503 + reason). It does not advertise itself as "low priority" — peers simply route to someone else. This avoids the Bittensor-shaped game where peers self-report degraded status to game ranking.

**Decision order** (first match wins): `Manual` → `OnBattery` → `ThermalLimit` → `OutsideTimeWindow` → `ConcurrencyLimit` → `ModelNotInAllowlist` → `Allow`.

**Alternatives Considered**:
1. **GUI slider in v0.1** — premature; TOML can ship today, UI can layer on later.
2. **DHT-broadcast load signal** ("I am at 80% capacity, please prefer others") — interesting but gameable; deferred to post-v0.1 reputation work.
3. **Single boolean "serve / don't serve"** — too coarse; users explicitly want time-of-day and battery as separate axes.

**Consequences**:
- Positive: operators understand the policy by reading a commented config file; reload is hot; clear refusal reasons give downstream routers actionable signal.
- Negative: TOML editing is unfriendly for non-technical operators (acceptable — v0.1 audience is technical contributors).
- Known UX wart: `PolicyEngine::should_serve` refuses *self*-traffic when on battery (operator sovereignty rule applies uniformly). v0.1.1 may add a "self-traffic always allowed" knob.

**References**:
- `crates/lucidd/src/policy.rs`
- MISSION.md (the auto-pause discussion in the early sprint)

---

### 2026-05-28: Hybrid signer-authorization policy (default-deny allowlist + PeerID-bind)

**Status**: Accepted (security hardening SEC-01; the v0.1 authorization model)

**Context**:
The 2026-05-28 audit's keystone finding (C1): `SignedManifest::verify()` checks a signature against the pubkey embedded *in the object*, proving "someone signed this" but not "an authorized party signed this." The lucidd relay handler didn't even call `verify()`, and plasm ran any self-signed WASM. With no authorization, any anonymous internet peer could spend a worker node's GPU / run arbitrary sandboxed code. A policy decision was required: how does a node decide which signed jobs to execute?

**Decision**:
**Hybrid.** A job is authorized if EITHER (a) its signer pubkey is in the operator's `authorized_submitters` allowlist, OR (b) the signer pubkey derives to the libp2p `PeerId` that delivered the request (PeerID-bind). Default-deny: empty allowlist + an `allow_unauthenticated_jobs = false` escape hatch (documented insecure, for local dev/testing). Server-side resource caps (`max_memory`/`max_duration`/`max_tokens`) clamp manifest-supplied values regardless of what the manifest claims.

**Alternatives Considered**:
1. **Pure allowlist** — simplest, matches the documented soft-launch plan, but requires out-of-band key exchange for every contributor.
2. **Pure open + rate-limit + reputation** — the eventual v0.2+ shape, but reputation infrastructure doesn't exist yet; open-without-it is the current vulnerability.
3. **Hybrid (chosen)** — allowlist for curated soft-launch peers, PeerID-bind so a connected peer is attributable even without prior allowlisting, escape hatch for local dev. Ships the safe default now with the v0.2 relaxation path already plumbed.

**Consequences**:
- Positive: closes anonymous-execution; default-deny is safe-by-default; PeerID-bind makes every accepted job attributable to a libp2p identity; caps bound resource abuse.
- Negative: contributors must be allowlisted (or rely on PeerID-bind semantics) — friction matching the intended soft launch.
- The decision was delegated to the agent during the "get'r done" hardening run; recommended option taken and flagged for Michael's review. Reversible via config.

**Revisit trigger** (revised 2026-08-24): default-deny is right *for now*. Flip the default toward open only after (a) LUCID has an approved workload-specific correctness-evidence and independent-validation path with explicit trust labels, (b) the inference infrastructure passes public-load, rate-limit, amplification, Sybil, and abuse controls, and (c) public-network qualification passes. Sharding is neither a prerequisite nor sufficient evidence for this flip. The trigger remains capability-gated, not date-gated; until it passes, use `allow_unauthenticated_jobs=true` for local development rather than weakening the production default.

**References**: `crates/lucidd/src/policy.rs`, `crates/lucidd/src/router.rs` (`make_inbound_relay_handler`), `crates/plasm/src/worker.rs`, SEC-01 task file.

---

### 2026-05-28: Document-and-justify unreachable advisories; cargo-deny scoped to first-party

**Status**: Accepted (security hardening SEC-02/SEC-00)

**Context**:
After upgrading wasmtime (27→36) and hickory (0.24→0.26) cleared 17 of 20 advisories, three remained that cannot be fixed without forking upstream: two hickory-proto 0.25.2 advisories reachable only via `libp2p-mdns 0.48` (which hard-pins `^0.25.2`), and one `nix 0.19.1` advisory pulled by `battery` only under `cfg(freebsd/dragonfly)`. Forcing a `[patch]` to a breaking hickory line would not compile; the nix code never builds on our targets. Question: fail the gate forever, or suppress?

**Decision**:
**Document-and-justify, never blanket-suppress.** Each accepted advisory is listed in `.cargo/audit.toml` AND `deny.toml` with a per-ID reachability justification and a "clear when…" condition. For `cargo deny`, unmaintained-crate checking is scoped `unmaintained = "workspace"` (encoded in config, not a CLI flag) so the gate fails only when a *first-party/direct* dependency goes unmaintained (actionable — this is the signal SEC-12 acted on for bincode), while transitive unmaintained crates we don't control stay visible in `cargo audit` output without blocking.

**Alternatives Considered**:
1. **Force `[patch]` to patched upstream lines** — doesn't compile (breaking API in a transitively-pinned crate); rejected.
2. **Blanket-disable advisory checking** — defeats the purpose; rejected.
3. **Document-and-justify with reachability analysis (chosen)** — honest, keeps `cargo audit`/`cargo deny` green and meaningful, with explicit revisit triggers tied to upstream releases.

**Consequences**:
- Positive: the CI advisory gate is both green and honest; a genuinely-new vulnerability still fails; revisit conditions are written down.
- Negative: the ignore list must be kept in sync between `.cargo/audit.toml` and `deny.toml` (noted in both files); accepted advisories require periodic re-review as upstreams release.

**References**: `.cargo/audit.toml`, `deny.toml`, `.github/workflows/security.yml`, SEC-00 / SEC-02 task files.

---

### 2026-05-28: bincode → postcard for signed DHT records (schema v2 clean break)

**Status**: Accepted (security hardening SEC-12)

**Context**:
`bincode 1.x` (unmaintained, RUSTSEC-2025-0141) was used directly in `registry.rs` both for the DHT wire envelope and for the canonical bytes that get Ed25519-signed in `SignedModelAdvertisement`. Because the encoding is part of the signed canonical bytes, swapping it changes what verifies.

**Decision**:
Migrate to **postcard** (maintained, deterministic, compact — good for signed payloads). Bump `ADVERTISEMENT_SCHEMA_VERSION` 1→2 and take a deliberate clean break: a v2 reader rejects v1 records on the schema-version check before signature verification. Acceptable because the v0.1 network is tiny. A single private helper produces both the signed canonical bytes and the wire encoding, so they cannot drift.

**Alternatives Considered**:
1. **bincode 2.x** — maintained successor but a different API and still less deterministic-by-design than postcard.
2. **Reuse canonical-JSON** (as manifests/receipts do) — consistent, but ~2× larger over the DHT.
3. **postcard (chosen)** — compact, stable wire format, deterministic, actively maintained.

**Consequences**:
- Positive: off the unmaintained crate; smaller records; one code path for sign + wire so no drift.
- Negative: v1↔v2 advertisements don't interoperate (clean break) — fine at v0.1 scale; postcard transitively pulls `heapless`→`atomic-polyfill` (itself unmaintained, transitive — accepted per the cargo-deny scoping decision above).

**References**: `crates/lucidd/src/registry.rs`, SEC-12 task file.

---

### 2026-05-29: Per-workload node implementations (diffusion is a separate node, not a LUCID mode)

**Status**: Accepted historical workload-boundary direction; first-party process-separation requirement superseded by the [2026-12-06 integration decision](#2026-12-06-multi-workload-engine-integration-opt-in-provision-and-staged-public-distribution).

**Context**:
Prompted by reviewing ComfyUI PR #7063 (single-host multi-GPU work-unit splitting for diffusion sampling) and asking what it implies for LUCID. The substrate (`phase-net`/`phase-identity`/`phase-manifest`/`phase-receipt`/`phase-protocol`/`phase-artifact-server`) is workload-agnostic by design; `JobSpec` is `#[non_exhaustive]` and the `Worker` trait was built so new workload types slot in (MISSION.md lists "phase-render" / image-gen / science as future). Question: should diffusion be a LUCID feature/mode, or its own node?

**Decision**:
**Diffusion (and other non-streaming, blob-output, non-autoregressive workloads) is a SEPARATE Phase node implementation** — its own daemon + its own `JobSpec` variant(s) + its own `Worker` impl + its own native API surface — sharing the same Phase substrate crates. Not a mode inside `lucidd`. The shape differences are fundamental, not cosmetic:

| Axis | LUCID (LLM inference) | Diffusion node |
|---|---|---|
| Client API (the compat wedge) | Ollama `/api/chat`, token streaming | ComfyUI graph / `diffusers` / A1111 `/sdapi` — different ecosystem |
| Result shape | stream of tokens; commitment = SHA-256 chain over chunks | large image/video blob (+ optional denoise-step previews) |
| Execution profile | autoregressive, KV-cache, latency-per-token, context length | fixed-step denoise loop, no KV-cache, batch/conditioning-parallel, VRAM = model+latents+VAE |
| Backend wrapped | llama.cpp / MLX | ComfyUI / diffusers / sd.cpp |
| Model format | GGUF | safetensors/checkpoints + LoRA/VAE/embedding ecosystem |
| Substrate stress | compute protocol; barely touches artifact-server | **hammers `phase-artifact-server`** — checkpoints are GBs, outputs are large blobs |

**Key observation**: diffusion is the workload that exercises the *content-addressed-blob half* of the substrate that LUCID v0.1 leaves mostly idle (LUCID's weights are out-of-band, outputs are small token streams). The substrate was designed with both halves; LUCID validates the compute half, a diffusion node validates the artifact half. This is evidence the workload-agnostic bet is sound — but only if we hold the line below.

**Present-day constraint (the actionable part)**: keep `phase-protocol` (`JobSpec`, `Worker`, `JobEvent`, the commitment model) free of inference-specific assumptions, so a diffusion node slots in **without substrate changes**. Any inference-ism leaking into the protocol layer (token-shaped events as the only event type, KV-cache concepts in the trait, Ollama assumptions in `phase-*`) is a substrate-first violation to be caught in review. This is "substrate first, then product" (MISSION.md principle 1) made concrete.

**Alternatives Considered**:
1. **Diffusion as a LUCID mode** — rejected; would force two unrelated API surfaces + result shapes + scheduling models into one daemon, and bleed inference assumptions into shared code.
2. **A generic "media" node covering inference + diffusion** — rejected; the only thing they share is the substrate, which is already the shared layer. A node's job is to be native to its ecosystem's clients.

**Consequences**:
- Positive: each node speaks its ecosystem's native protocol (compatibility-as-wedge, per-domain); the substrate stays clean; proves workload-agnosticism with a second real consumer.
- Naming: substrate crates stay `phase-*`; node flagships get product brands. The diffusion flagship is named **LUMEN** (decided 2026-05-29). Rationale: it extends LUCID's light metaphor (Phase → LUCID → LUMEN reads as one deliberate optics/wave-physics family), the word carries an unambiguously positive meaning (luminous flux; "light" in Latin; illumination/making-visible) independent of any backronym, and it dodges two traps that killed the alternatives — **PRISM** (the name of the NSA mass-surveillance program; brand-radioactive for a credibly-neutral anti-surveillance project) and **MIRAGE** (connotes illusion/"not real" — exactly the deepfake/synthetic-misinformation anxiety a generative-image tool should not lean into). Node roster: `plasm` (WASM), LUCID (LLM inference), LUMEN (diffusion). **Trademark caveat to verify at launch**: Unreal Engine's global-illumination system is also called "Lumen" — different category (game-engine feature vs. distributed-compute product), but check before public launch. Substrate-side working name remains `phase-render` until the node exists.
- Timing: post-LUCID-v0.1, likely parallel to / after LUCID v0.2. Not now. Recording it now is to (a) confirm the substrate bet and (b) constrain what does NOT leak into `phase-protocol` during LUCID development.

**References**: MISSION.md (layering + "Future" nodes), `crates/phase-protocol/` (`JobSpec` `#[non_exhaustive]`, `Worker`), ComfyUI PR #7063 (the prompt).

---

### 2026-05-29: Verifying sharded / partial computation is an unsolved open problem (recorded risk)

**Status**: Open problem — recorded, not solved. Blocks the trust story for v0.2 `ShardWorker` (LUCID sharding) and for any distributed diffusion.

**Context**:
v0.1's verifiable-compute guarantee rests on the commitment accumulator (`phase-protocol/commitment.rs`): a worker folds emitted output chunks into a SHA-256 chain, signs the terminal state, and a verifier **replays the received chunks** to confirm the worker produced exactly what it signed. This works because the verifier *has* the output and can cheaply recompute the commitment over it. SEC-05 wired this into the consumer side (receipt verify + bind).

That model **breaks for sharded / partial computation**:
- **Sharded LLM (v0.2 ShardWorker)**: a peer computes an intermediate hidden-state tensor for layers N..M and hands it to the next peer. There is no cheap way for the requester to verify that tensor is correct without re-running those layers (which defeats the point of offloading them). The commitment-replay trick doesn't apply — you can't replay what you didn't run.
- **Distributed diffusion**: same shape — a peer denoises some steps / some conditioning; verifying it did so honestly means re-doing the work. Worse, cross-hardware float nondeterminism means two *honest* GPUs produce slightly different outputs, so bitwise reproduction fails and you're into fuzzy/perceptual comparison.

This is a genuinely hard, partly-open research area (verifiable/attested computation, redundant execution + voting, ZK proofs of inference — all expensive or immature). It is distinct from, and harder than, the token-commitment v0.1 ships.

**Candidate directions (none chosen)**:
1. **Redundant execution + cross-check** — run the same shard on K peers, compare (with a tolerance for float nondeterminism), trust the majority. Costs Kx compute; tolerance tuning is fiddly.
2. **Reputation + random spot-checking** — occasionally re-run a shard yourself and ding peers that diverge. Probabilistic, cheap, pairs with the reputation system already planned for v0.2.
3. **Trusted execution (TEE/attestation)** — strong but hardware-gated and against the "anyone's consumer GPU" ethos.
4. **ZK proofs of inference** — cryptographically ideal, currently far too expensive for real model sizes.

**Consequences / why recorded now**:
- The v0.2 sharding milestone must treat "how do we verify a peer's partial result" as a **first-class design problem with its own decision**, not an afterthought — the v0.1 receipt/commitment machinery does not cover it.
- This is *why* default-deny authorization (the 2026-05-28 hybrid-authz ADR) matters **more**, not less, once peers compute partial results for each other: until partial-compute verification exists, you want jobs flowing only among attributable/curated peers. Ties directly to the "flip the authz default once infra can handle it" trigger.
- Likely landing spot: redundant-execution + reputation spot-checking (2 + 1 combined) as the pragmatic v0.2 answer, with TEE/ZK as later research. Not decided here.

**References**: `crates/phase-protocol/commitment.rs`, `crates/lucidd/src/router.rs` (SEC-05 receipt verify+bind), the 2026-05-28 hybrid-authz ADR, releases/lucid (v0.2 `ShardWorker`).

---

### 2026-05-31: Rename `ExoProxyWorker` → `ShardWorker` (trademark hygiene)

**Status**: Accepted

**Context**:
The v0.2 sharded-inference worker was provisionally named `ExoProxyWorker` after [exo](https://github.com/exo-explore/exo) (exo-explore), the open-source distributed-inference project whose approach it would proxy/wrap. Flagged before the name calcified into public type names / `JobSpec` / docs.

**Decision**:
Rename to **`ShardWorker`** (descriptive: multi-node sharded inference). Two-axis reasoning:
- **License axis (fine):** exo is reported **Apache-2.0** — permissive, compatible with both the Apache-2.0 substrate and lucidd's AGPL-3.0, no copyleft contamination. Wrapping/deriving exo code is fine with attribution. *(Verify exo's actual LICENSE file before integrating.)*
- **Trademark axis (the reason for the rename):** Apache-2.0 **§6 explicitly does NOT grant trademark rights** — the permissive code license gives zero right to use the *name* "exo." And exo Labs operates in LUCID's exact market (distributed inference on heterogeneous consumer hardware), so baking "Exo" into our own component name creates a real likelihood-of-confusion / implied-affiliation problem. Nominative fair use still allows *referring* to exo in prose ("ShardWorker can proxy to an exo cluster", "exo-compatible") — that's lawful and accurate; what's dropped is "Exo" as part of *our* name.

**Alternatives Considered**: `PipelineWorker` (names the parallelism style), `MeshWorker` (device-mesh framing). `ShardWorker` chosen as the plainest/most unambiguous.

**Consequences**: pure-docs rename (v0.2 unbuilt, no code yet) across MISSION.md, this file, and `releases/lucid/{index.yaml,README.md}`. The MISSION.md reference to "exo's partitioning" as upstream prior art is intentionally **kept** — that's nominative reference to the external project, not our naming. Same naming discipline as PRISM→LUMEN (2026-05-29): pick names with no baggage.

**References**: `releases/lucid/index.yaml` (v0_2 backends), the 2026-05-29 per-workload-node ADR, [exo-explore/exo](https://github.com/exo-explore/exo).

---

### 2026-06-09: Apple on-device AI — no Foundation Models backend; Core AI is the license-clean path

**Status**: Accepted (constraint + backlog direction). Full investigation: [`research/2026-06-09-apple-coreai-foundation-models.md`](research/2026-06-09-apple-coreai-foundation-models.md).

**Context**:
Evaluated Apple's two 2026 on-device AI frameworks for a possible Apple-native LUCID worker. *Core AI* (Core ML successor) is a bring-your-own-model on-device runtime; *Foundation Models* is Apple's own LLM with Private Cloud Compute routing. They're easy to conflate; the distinction is load-bearing.

**Decision**:
1. **Never build a Foundation Models backend for LUCID.** Two independent reasons: (a) it's licensed for use within your app for your user, not to relay/resell compute to network peers, and its "more reasoning" path routes to Apple's Private Cloud Compute (the centralized off-switch we exist to avoid); (b) its acceptable-use policy is **structurally unenforceable for a neutral relay** — LUCID serves uninspectable peer prompts, so the operator can't guarantee compliance and is in violation the instant a peer requests anything on Apple's prohibited list. Guardrail, not roadmap.
2. **Core AI is the legitimate Apple-native path** for running *our own* converted open-weights models on device — license-clean (the `.aimodel` is our weights; the framework imposes no model license), and LLM-purpose-built (`coreai-torch` ships attention/RoPE/RMSNorm/MoE conversion composites; targets the Neural Engine).

**Consequences**:
- A future `CoreAIWorker` is an **ANE efficiency backend** — the "donate your idle Mac overnight" profile (pairs with the M7 battery/thermal auto-pause), distinct from MLX (GPU, peak throughput). More integration work than MLX (you supply the tokenizer/KV-cache/sampling harness; both need a Swift bridge to the Rust daemon). **Sequenced after MLX; gated on confirming the public API exposes KV-cache / stateful decode.**
- Strategic: Apple's on-device + PCC push *validates* the on-device thesis while contrasting with LUCID's un-captured model (open weights, cross-vendor, no single cloud). Launch-narrative asset.

**References**: the research report above; `releases/lucid/index.yaml` (backends); LUCID M3 MlxWorker (deferred).

---

### 2026-06-09: Embeddings ride the existing OutputChunk commitment/receipt machinery

**Status**: Accepted. Implemented in PR #10 (`tasks/2026-06/260609_lucid-v0.1.1-gaps.md`).

**Context**:
LUCID needed `/api/embed` (+ legacy `/api/embeddings`). An embedding returns a vector, not a token stream, so the naive move would be a new `JobResult` shape and a separate verification path. `JobResult` already commits over the `OutputChunk` stream (SHA-256 fold) and SEC-05 already verifies+binds peer receipts against that commitment.

**Decision**:
Add `JobSpec::Embedding(EmbeddingJobSpec { model_cid, input })` and `JobSpecKind::Embedding` (`#[non_exhaustive]` minor bump), but **do not** add a new result type. A worker emits one `OutputChunk { kind: "embedding", data: serde_json::to_vec(&Vec<f32>), seq: <input index> }` per input, then a normal terminal `Final`. The HTTP layer collects `"embedding"`-kind chunks, decodes each `Vec<f32>`, and orders by `seq`.

**Consequences**:
- The entire commitment/receipt path — including SEC-05 `verify_peer_receipt` (signature, job_id bind, worker-pubkey→PeerId bind, commitment replay) — covers embedding relays **unchanged**. Relay accept + the `MAX_PROMPT_CHARS` input cap simply learned the `Embedding` arm.
- Wire convention is shared by every backend: EchoWorker (deterministic SHA-256-seeded vector) and LlamaCppWorker (real, via a separate `--embeddings` instance) both follow it, so the collector is backend-agnostic.
- A pre-v0.1.1 node refuses an `Embedding` job cleanly (decode/verify fail) — same clean-break posture as the postcard schema bump.

### 2026-06-09: Self-traffic bypasses donation-protection gates (honors only manual_pause)

**Status**: Accepted. Implemented in PR #10.

**Context**:
The M5 router reused `PolicyEngine::should_serve` for the operator's OWN requests, so a laptop on battery returned 503 to its owner's `curl` — the auto-pause gates (battery/thermal/time-window/concurrency/model-allowlist) exist to protect a contributor from the *network's* load, not from themselves.

**Decision**:
Add `should_serve_self(model_id)` → `decide_self`, which honors **only** `manual_pause` (the operator's explicit "this node is off"). The router's self-initiated path (`route()`) uses it; the inbound relay handler keeps the full `should_serve` gate (sovereignty there is donation-protection by definition).

**Consequences**:
- The operator can always use their own GPU (on battery, off-hours, for a model not in the network allowlist); only an explicit manual pause stops them.
- Alternatives considered and rejected for v0.1.1: also gating self-traffic on thermal/system-pause (hardware protection) — deferred as a tunable; llama.cpp/OS thermal throttling apply underneath, and a single self-query while warm is the operator's call. Revisit if it becomes a real "cooked my GPU" problem.

---

### 2026-06-09: Workers sign receipts with the node identity; echo model CID consistency

**Status**: Accepted. Found + fixed during the post-PR-#10 two-node authz demo (`tasks/2026-06/260609_lucid-v0.1.1-gaps.md`); branch `lucid-sec05-receipt-binding`.

**Context**:
The two-node authz demo (default-deny reject → escape-hatch accept) exposed two latent bugs that made it impossible without code changes:
1. `main.rs` advertised the echo model under a hardcoded `ModelCid([0u8; 32])`, but every name→CID resolver (`registry::find_peers_by_model_id`, the llama-cpp auto-advertise loop) uses `ModelCid::from_model_id(name)`. A consume-only peer looking up "echo" computed a different CID and never matched → echo was undiscoverable cross-peer.
2. Both workers were built with a **random** identity (`EchoWorker::new()`, `NodeIdentity::generate()` for llama). SEC-05's `verify_peer_receipt` binds `worker_pubkey → delivering PeerId`; with a random worker key that bind ALWAYS failed, so a peer-served job's `x-lucid-receipt-verified` could never be `true` — the SEC-05 receipt-binding feature was effectively dead on the peer path.

**Decision**:
1. Advertise the echo model under `ModelCid::from_model_id("echo")` — consistent with every other CID derivation.
2. Construct both workers with the node's identity (`node_identity.clone()`) so a peer can bind a relayed receipt to the serving node's PeerId. The client-submission identity stays SEPARATE from the node identity on purpose — that separation is what makes a node's own routed job require allowlisting (it is not auto-authorized by the SEC-06 PeerID-bind), which is exactly what the default-deny demo relies on.

**Consequences**:
- `x-lucid-receipt-verified: true` now actually achievable for peer-served jobs (demo-confirmed). SEC-05 binding is real on the peer path.
- Echo nodes are discoverable cross-peer (the demo's node B found node A in ~1s).
- **Related deferred bug (NOT fixed):** the policy notify-watcher watches the config file's parent directory and reload-loops on any file change there (e.g. a co-located log). Harmless in prod (policy in `~/.config/lucidd`, logs in journald); scope the watch to the file in a future change.

**References**: `tasks/2026-06/260609_lucid-v0.1.1-gaps.md`; SEC-05 (`router.rs::verify_peer_receipt`); the 2026-06-09 embeddings ADR above.

---

### 2026-08-09: Content identity, signed alias/provider records, and verification-before-exposure

**Status**: Accepted for the LUCID v0.2 implementation checkpoint; physical multi-gigabyte/two-network acceptance remains open.

**Context**:
LUCID v0.1 derived a placeholder `ModelCid` from a human model name and `/api/pull` could only register a file already present. That cannot safely support network transfer: names are mutable, the DHT is untrusted, provider availability differs from inference capacity, and partially downloaded bytes must never become worker-visible.

**Decision**:

1. A production GGUF `ModelCid` is the exact 32-byte SHA-256 of the verified weight file. The explicit `EchoWorker` alone may use the clearly named development-only name hash; production alias resolution, pull, llama.cpp, and MLX reject that shortcut.
2. A human alias maps to immutable content through a versioned Ed25519-signed alias record binding normalized alias, exact CID, size, format, publisher, sequence, creation, and expiry. Records are short-lived, replay/rollback protected per `(alias, publisher)`, and persisted through a private bounded atomic replay checkpoint.
3. Conflicting valid publishers are returned as conflicts rather than resolved by arrival order. An exact CID and/or publisher pin may narrow the set but cannot weaken verification.
4. Content-provider claims are separately signed, expiring, PeerId-bound records. Possessing bytes is not equivalent to having the model loaded or accepting inference.
5. Transfer uses the existing Phase artifact store plus a workload-neutral bounded libp2p blob stream. A peer supplies bytes for an already selected CID; it never supplies an arbitrary URL or filesystem path.
6. Pulls write to bounded staging, resume only the same CID, re-hash the complete file, atomically commit, checkpoint the content catalog, and publish registry/provider state only after verification. Startup restore re-hashes catalog entries before exposing them.
7. MLX content uses a domain-separated canonical bundle root (`sha256:phase/mlx-bundle-root/v1`) because the runtime consumes a directory, not one GGUF. Relative path, size, and bytes of every accepted regular file contribute to the root.

**Alternatives considered**:
- Continue name-derived CIDs — rejected because they identify aliases, not bytes.
- Trust a publisher URL or HTTP checksum — rejected because it moves authority outside the signed Phase identity/content contract.
- Choose the first valid alias record — rejected because DHT arrival order is attacker-influenceable.
- Expose installed content before backend/catalog commit — rejected because failures could leave executable registry state pointing at invalid or absent bytes.

**Consequences**:
- Positive: content identity is independently reproducible, conflicts remain visible, provider failover cannot change target bytes, and no unverified partial can execute.
- Negative: whole-file GGUF hashing is O(file size), and the first schema supports one-file GGUF plus a separate canonical MLX bundle-root contract rather than a general Merkle/chunk CID.
- Completion is not implied: real multi-gigabyte pull/resume and cold third-node alias resolution remain release gates.

**References**: `crates/lucidd/src/{registry,content}.rs`, `crates/phase-artifact-server/src/artifacts.rs`, `crates/phase-net/src/{protocol,discovery}.rs`, `tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md`.

---

### 2026-08-09: Live relay v2 uses opaque bounded substreams; negotiation time is not frame-idle time

**Status**: Accepted for the LUCID v0.2 implementation checkpoint; physical first-token/load acceptance remains open.

**Context**:
The v1 request/response relay batches a completed `Vec<JobEvent>`, so it cannot provide genuine remote token streaming or mid-job cancellation. Early Linux qualification also exposed a subtler issue: applying the caller's legal 250 ms post-open idle timeout to the shared control mutex and multistream negotiation made valid requests fail under bounded CPU load before a substream existed.

**Decision**:

1. Add versioned workload-neutral live-relay substreams carrying bounded opaque open/control/event/receipt envelopes. `phase-net` validates schema, job binding, sequence, lifecycle, size, idle/total deadline, and cancellation without interpreting tokens, embeddings, or Ollama.
2. LUCID v2 forwards each validated worker event as it arrives, folds exactly delivered output chunks into the commitment, and verifies the terminal signed receipt against manifest, job, serving PeerId, commitment, and chunk count.
3. v1 fallback is permitted only when v2 negotiation is unsupported and no output has been exposed. Batch fallback remains explicitly distinguishable; a partial live stream is never replayed/retried as success through another peer.
4. v1 and v2 inbound paths share one concurrency gate and one manifest replay cache so protocol selection cannot double operator limits.
5. Control-lock wait, multistream selection, and the initial open write use a dedicated 10-second negotiation budget capped by the request's absolute total deadline. The caller-provided idle timeout begins only after establishment and bounds silence between frames.
6. Test harnesses wait for observed swarm state and use explicit producer gates; heavyweight loopback swarms are serialized to prevent host scheduler variance from changing protocol assertions.

**Consequences**:
- Positive: remote output is genuinely incremental, cancellation and receipt state stay attributable, and the minimum legal idle timeout works under constrained Linux scheduling.
- Negative: v1 compatibility adds a guarded pre-output branch, and live streams cannot migrate after client-visible output without a separately designed resumable-output protocol.

**References**: `crates/phase-net/src/{protocol,discovery}.rs`, `crates/lucidd/src/router.rs`, `crates/lucidd/tests/http_api.rs`, `tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md`.

---

### 2026-08-09: Reachability services are explicit infrastructure roles; rendezvous assists but never authorizes

**Status**: Accepted for the LUCID v0.2 implementation checkpoint; public rendezvous admission, real consumer-NAT/DCUtR, and fleet acceptance remain open.

**Context**:
Ordinary peers need relay reservations, rendezvous discovery, AutoNAT, and DCUtR without accidentally becoming public infrastructure. Relay/rendezvous services need hard bounds and must share the existing authenticated swarm rather than introducing a second identity or network stack.

**Decision**:

1. `phase-net` retains one `CombinedBehaviour`/driver and exposes explicit `Peer` versus `Infrastructure` reachability roles. Ordinary peers cannot enable relay, AutoNAT, or rendezvous servers.
2. Infrastructure roles are operator opt-in and share bounded configuration. Circuit relay and AutoNAT serving are enabled only for infrastructure mode. The optional rendezvous server surface exists in `phase-net`, but public `lucidd` serving remains disabled until hard global/per-peer/per-namespace registration quotas exist.
3. Ordinary LUCID nodes request circuit reservations from pinned public PeerIds, may register/discover through an explicitly available bounded rendezvous service, and de-duplicate results with existing DHT/mDNS/configured discovery. A configured relay is not assumed to provide rendezvous.
4. DCUtR may upgrade an authenticated relayed connection to direct; a failed upgrade preserves the relay path. Observable connection state labels direct versus relayed rather than inferring topology from configuration.
5. Rendezvous is discovery assistance only. Identity, authorization, model capability, alias/content verification, and policy remain independently enforced.

**Consequences**:
- Positive: no duplicate swarm/identity exists, infrastructure cannot be enabled by an ordinary-node typo, and tests can assert an exact relayed path independently from DCUtR.
- Negative: loopback coverage does not establish real NAT success; physical topology and capacity evidence remain required; public rendezvous cannot deploy from `lucidd` until its admission layer is complete.

**References**: `crates/phase-net/src/discovery.rs`, `crates/lucidd/src/main.rs`, `crates/lucidd/systemd/lucidd-relay.service`, `tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md`.

---

### 2026-08-09: Reputation is private local evidence, not global truth; redundancy is bounded and literal

**Status**: Accepted for the implementation checkpoint; multi-peer adversarial/load acceptance remains open.

**Context**:
Routing needs attributable history without turning reputation into a centralized score, storing private prompts/results, or pretending agreement proves computation correct. Redundant execution can detect literal disagreement for deterministic work but can amplify cost and cannot safely compare arbitrary nondeterministic or cross-backend output.

**Decision**:

1. Store versioned, privacy-minimal local evidence containing observer/remote PeerIds, job-spec hash/class, exact model CID, protocol/software version, timestamp, classified outcome, and optional output commitment. Raw prompts, tokens, embeddings, model bytes, and other result payloads are not representable in the schema.
2. Stable domain-separated event IDs make duplicate ingestion idempotent. The private append-oriented file is bounded, checksummed, corruption-detecting, partial-tail recoverable, compactable, and retention-limited.
3. Derived assessment remains separate from raw evidence, local to one observer, decayed over time, confidence-weighted by evidence volume, deterministic on ties, and subordinate to explicit operator pin/block precedence. Cold peers receive a bounded opportunity rather than inherited trust.
4. Evidence taxonomy distinguishes cryptographic/protocol failures, policy/capacity refusals, pre-output network failures, mid-stream loss, cancellation, timeout, and redundant comparison outcomes so unrelated outages do not become false maliciousness claims.
5. Automatic redundant execution is disabled by default. When enabled it is deterministic-sampled, concurrency/cost bounded, uses two distinct peers, and is eligible only for exact-CID seeded deterministic inference with signed equivalent backend capabilities. Literal commitments can show agreement/disagreement; they do not identify the dishonest peer or prove correctness. Embeddings/nondeterministic results remain incomparable without an approved tolerance contract.
6. Reputation does not flip the default authorization policy and does not solve ShardWorker partial-tensor verification.

**Consequences**:
- Positive: operators can inspect attributable evidence without creating a global authority or privacy archive; redundant checks cannot silently multiply unbounded work.
- Negative: confidence is observer-local and Sybil/collusion limits remain; a larger physical adversarial campaign is still required.

**References**: `crates/lucidd/src/reputation.rs`, `crates/lucidd/src/router.rs`, `tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md`.

---

### 2026-08-09: MLX remains a pinned local subprocess adapter with explicit unverified hardware status

**Status**: Accepted for the implementation checkpoint; real Apple Silicon inference is not yet accepted.

**Context**:
`mlx_lm.server` has a different command, lifecycle, HTTP/SSE protocol, and failure profile from `llama-server`. Treating it as a flag on `LlamaCppWorker` would merge incompatible supervisors. Conversely, creating another registry/router/API/receipt stack would violate the LUCID architecture. Python entry points and model directories also create mutable-code/content risks that must fail closed.

**Decision**:

1. Implement `MlxWorker` beside `LlamaCppWorker` inside `lucidd`, reusing the existing `Worker`, router, policy, API, commitment, receipt, node identity, and signed registry/content paths.
2. The first contract is macOS ARM64 only, one canonical immutable bundle, one in-flight job, inference only, loopback HTTP/SSE, forced `default_model`, and no adapters, draft models, embeddings, remote model identifiers, redirects, proxies, or remote code.
3. Target `mlx-lm==0.31.3` and `mlx==0.31.2`, but label runtime attestation and hardware acceptance unverified until a real offline-pinned Apple Silicon run exists. Compilation or fixture success cannot upgrade that claim.
4. Hash and pin the runtime entry-point bytes and canonical model bundle; reject writable/symlinked/hardlinked/ambiguous/excessive entries and revalidate before spawn/request. Any post-construction mutation, malformed/oversized stream, EOF without terminal state, timeout, or cancellation invalidates and terminates the server.
5. Reuse Phase output commitments and node-identity-signed receipts. Unsupported platforms fail before paths or network are touched.

**Consequences**:
- Positive: backend-specific risk stays inside one adapter while LUCID semantics remain shared and testable on non-Apple CI.
- Negative: the adapter has a documented loopback port bind race because upstream cannot inherit a reserved listener; real model, thermal, power, cancellation, crash, and remote-relay acceptance remain mandatory.

**References**: `crates/lucidd/src/worker_mlx.rs`, `crates/lucidd/src/main.rs`, `tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md`.

---

### 2026-08-10: The first independent foundation site runs Phase locally; web ingress is a separate Tailscale-backed proxy

**Status**: Accepted for deployment and physical-test staging; provisioning and acceptance evidence remain open.

**Context**:
Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM)’s Sonic public IPv4 is DHCP-assigned and the existing public host also serves unrelated HTTP applications through Caddy. A small public cloud host can supply a stable IP and independent network context, but blindly forwarding TCP `80/443` or Phase traffic to the mutable Sonic address would preserve the home-link dependency and would not create the required public circuit-relay actor.

**Decision**:

1. Provision the first independent foundation site on a small DigitalOcean Ubuntu x86_64 host with a Reserved IPv4. Start with 1 vCPU, 2 GB RAM, and 50 GB disk; deploy a prebuilt qualified binary rather than compiling or storing models there.
2. Run the existing bounded `lucidd --mode infrastructure` service locally. Public native Phase/libp2p TCP `4001` terminates at that process and is never redirected to Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) or the Sonic address.
3. Terminate public web TCP `80/443` in Caddy on the cloud host. Caddy may reverse-proxy the existing web origins to Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) through Tailscale, which provides a stable encrypted upstream independent of Sonic DHCP churn. The LUCID HTTP API stays loopback-only and Ollama remains private.
4. Treat Tailscale as the administration/recovery plane, not the Phase acceptance data path. The external requester must reach Mac M1 Max (32GB RAM) through Phase’s configured public relay so the test cannot pass merely because both machines share a tailnet.
5. Use Mac M1 Max (32GB RAM), the M1 iMac with 16 GB RAM, as the Apple Silicon inference contributor and MLX acceptance candidate. Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) remains a transitional origin/relay until its backup, Ubuntu 26.04 LTS upgrade, and post-upgrade audit pass.
6. Do not claim public rendezvous from this deployment. `lucidd` keeps `rendezvous_server: None` until hard global/per-peer/per-namespace registration quotas exist; bootstrap, DHT, circuit relay, AutoNAT, and configured-peer paths are the first-site scope.

**Consequences**:
- Positive: Phase gains a stable public failure domain and real relay actor; home DHCP churn no longer controls Phase ingress; web migration can happen independently over the tailnet.
- Negative: the proxied web origins still depend on Ubuntu Laptop (2012 Retina MacBook Pro, 16GB RAM) and the home connection; one cloud site is not geographic fleet resilience; public rendezvous and the physical intended-stream evidence remain incomplete.

**References**: `crates/lucidd/src/main.rs:756-803`, `crates/lucidd/systemd/lucidd-relay.service:17-40`, `releases/lucid-v0.2/reachability-plane.md`, `releases/lucid-v0.2/network-operations.md`, `tasks/2026-08/260809_lucid-v0.2-implementation-linux-qualification.md`.

---

### 2026-08-24: Separate transcript integrity from computation correctness; measure whole-model parallelism before tensor sharding

**Status**: Accepted as LUCID architecture and research sequencing; implementation and public-network validation remain open.

**Context**:
LUCID already verifies that a persistent peer identity signed a receipt bound to the dispatched job and to the exact output chunks received by the requester. `crates/lucidd/src/router.rs:1596-1612` documents the signature, job, PeerId, and commitment-replay checks. Those checks establish attributable transcript integrity: they detect tampering, truncation, substitution, and wrong-peer receipts. They do not establish that the serving backend loaded the claimed model, used the claimed precision/software, or performed the claimed computation correctly.

Bounded redundant execution is intentionally narrower. It samples exact-CID seeded inference on two backend-equivalent peers and compares terminal commitments (`crates/lucidd/src/router.rs:1164-1247`, `crates/lucidd/src/router.rs:1305-1330`). Agreement is useful empirical evidence, but it is not cryptographic proof and cannot identify the dishonest peer when results disagree without a trusted reference.

The current architecture can also distribute useful work without splitting one model execution across untrusted peers. Each eligible peer can execute a complete job independently, at its own bounded concurrency and pace, using the existing router, worker, receipt, model-capability, and content-plane machinery. That path should be measured before LUCID accepts the verification, coupling, and failure-recovery costs of intermediate-tensor transport.

**Decision**:

1. Treat signed receipts and replayed output commitments as proof of provenance and transcript integrity only. Product language and API trust labels must not call them proof of correct model execution.
2. Add any future model-execution correctness signal through a versioned, bounded, workload-specific evidence seam. LUCID owns the evidence meaning and validator policy; the workload-neutral Phase substrate may transport and commit opaque evidence but must not interpret inference activations, traces, tokens, model formats, or backend semantics.
3. Bind correctness evidence to the exact job/manifest hash, model CID, backend and precision class, output commitment, software/protocol version, evidence method/version, and serving peer. An independent validator records its own identity, method/version, verdict, and confidence or trust label. Evidence generation and validation must not collapse into the same trust boundary.
4. Describe validator output honestly as empirical or probabilistic evidence unless a separately approved construction supplies a stronger guarantee. Unsupported, incomparable, expired, malformed, budget-exhausted, and disagreement outcomes remain distinct from pass/fail.
5. Prioritize and benchmark independent whole-model job parallelism before cross-peer tensor sharding. Peers may differ in backend, throughput, concurrency budget, and availability; scheduling uses coarse signed capabilities such as `ModelCapabilities` (`crates/lucidd/src/registry.rs:685-711`) and does not require fine-grained private hardware telemetry.
6. Reuse the existing signed alias/provider and verified CID pull paths to distribute exact model revisions. Do not create a second model/version broadcast or artifact transport for validators or parallel workers.
7. Keep `ShardWorker` blocked until both the whole-model baseline is characterized and its existing partial-compute verification gate passes. Proceed only if a demonstrated workload cannot fit or meet its required latency through whole-model scheduling and the added sharding trust/cost trade-off is explicitly accepted.
8. Decouple the open-authorization trigger from sharding. Correctness-evidence validation, load/amplification limits, Sybil/abuse controls, and public-network qualification govern that decision.
9. Do not add training or optimization-loop semantics to LUCID v0.2 or to `phase-*`. Any later long-running independent workload must be introduced as a separately approved job kind/application layer that reuses the substrate boundary.

**Consequences**:
- Positive: makes the existing receipt guarantee precise; prevents integrity evidence from being overstated as correctness proof.
- Positive: creates a narrow upgrade seam for backend-specific validation without contaminating generic Phase APIs.
- Positive: extracts network value from heterogeneous peers using current complete-job semantics before paying the complexity cost of cross-peer tensor execution.
- Positive: keeps model distribution content-addressed and version-bound through one existing content plane.
- Negative: independent validation consumes bounded extra compute and still may not prove correctness; trust labels and validator policy become product-visible complexity.
- Negative: whole-model parallelism cannot serve a model that fits no eligible peer and may not satisfy a single request's latency goal; those measured limits become evidence for or against ShardWorker.

**References**: `releases/lucid-v0.2/reputation-and-redundant-verification.md`, `releases/lucid-v0.2/shardworker.md`, `crates/phase-protocol/src/job_spec.rs:35-81`, `crates/phase-protocol/src/worker.rs:315-378`, `crates/phase-protocol/src/commitment.rs:29-86`, `crates/lucidd/src/router.rs:1164-1398`, `crates/lucidd/src/router.rs:1550-1678`, `crates/lucidd/src/registry.rs:685-711`.

---

### 2026-12-01: Single-Source-of-Truth Pool Fit, Two-Tier Memory Budget Ceiling, and Idle Subprocess Reaping

**Status**: Accepted

**Context**:
Physical 3-GPU qualification of an 81 GB model (`deepseek-v4-flash:0731`) exposed three coupled architectural inconsistencies across `lucidd` and `apps/lucid-desktop`:
1. `GET /api/lucid/models` fell back to raw GGUF file size comparisons even when the Slice Quorum engine actively tracked the model, causing Models/Chat to show `"Ready · Sharded"` while Cluster reported `waiting` (`18/27` slices) and Chat returned `503`.
2. Desktop's Allocation slider allowed explicit budgets up to `max_memory_budget_bytes` (75% Metal / 90% CUDA), while `probed_capacity()` passed `recommended_max_model_bytes` (65% Metal / 80% CUDA) into `effective_helper_budget()`, silently clamping explicit budgets (e.g., 90 GiB -> 82.2 GiB) and stranding slices short of quorum.
3. Warm `llama-server` subprocesses (and their remote `ggml-rpc-server` allocations on helpers) stayed resident until LRU cap (`3` models) or the 2-hour tunnel idle ceiling, holding tens of gigabytes of GPU memory across idle cluster peers.

**Decision**:
1. **Single-source-of-truth pool fit (`crates/lucidd/src/ollama/mod.rs`)**: Whenever the Slice Quorum engine tracks a model, `fits_pool` and `pool_mode` derive strictly from the live quorum verdict (`quorum_ready`), and `shortfall_bytes` derives from missing slices. Un-imported discovered GGUFs apply an explicit `+25% + 2 GiB` runtime/KV headroom heuristic.
2. **Two-tier memory budget ceiling (`crates/lucidd/src/cluster/offer.rs:effective_helper_budget_with_ceiling`)**: Keep `Auto` (`None`) at the conservative `recommended_max_model_bytes - 1 GiB` baseline (65% Metal / 80% CUDA), while honoring explicit operator Allocation / Helper Budget settings (`Some(bytes)`) up to `max_memory_budget_bytes` (75% Metal / 90% CUDA, capped at 1 TiB).
3. **Idle model reaping (`crates/lucidd/src/worker_llama/mod.rs:watch_idle_models`)**: Automatically unload unused `llama-server` instances after `idle_unload_timeout` (default `10 minutes`) using an atomic `remove_if` check (`Arc::strong_count(model) == 1` and `last_used >= timeout`), guaranteeing zero mid-stream interruptions while closing `--rpc` proxies so helper Metal/CUDA buffers release promptly.
4. **Low-latency shard-RPC TCP transport (`crates/phase-net/src/discovery/mod.rs`)**: Enable `TCP_NODELAY` on libp2p TCP and use `256 KiB` shard-RPC splice buffers so chatty `ggml-rpc` calls avoid the 40 ms Nagle/delayed-ACK stall.

**Alternatives Considered**:
- Raising `recommended_max_model_bytes` globally to 75%/90% (rejected: `Auto` should remain conservative on shared desktops/laptops, while intentional operator slider choices should be honored up to `max_memory_budget_bytes`).
- Relying on the 2-hour shard-RPC tunnel timeout to free helper VRAM (rejected: leaves 10-80 GB pinned across household machines for two hours after a single chat).

**Consequences**:
- Positive: Models, Cluster, Activity Monitor, and Chat always agree on availability and shortfall; 90 GiB on a 128 GB Mac unlocks `21` local slices (`27/27` ready for 81 GB DeepSeek); idle local + helper GPU memory reclaims cleanly after 10 minutes; wired CUDA shard-RPC streaming reaches `94.5 MiB/s`.
- Negative: First cold load after an idle unload re-loads from `ggml-rpc-server -c` local SSD cache (fast on SSD, though still requires an initial push until `SignedFragmentManifest` helper pre-seeding is wired).

**References**: `tasks/2026-12/261201_three-gpu-deepseek-pool-sharding-and-hig.md`, `releases/lucid-v0.2/fleet-progress-report.md`, `crates/lucidd/src/cluster/offer.rs:207-265`, `crates/lucidd/src/worker_llama/mod.rs:696-735`, `crates/phase-net/src/discovery/mod.rs:140,1483-1487`, commit `7b0f59a`.

---

### 2026-12-06: Multi-workload engine integration, opt-in provision, and staged public distribution

**Status**: Accepted — development integration merged to local `main` at `7e3547a`; public distribution and remote PLASM execution are not qualified by this decision.

**Context**: Phase is the workload-neutral substrate. LUCID (text inference), LUMEN (diffusion), and PLASM (WASM compute) are complementary workload families, not competing products. A single user-facing workspace and managed engine avoid duplicate identities, competing runtime ownership, and uncoordinated resource use. The 2026-05-29 separate-node decision is superseded specifically for the first-party Desktop integration: workload separation remains, but process separation is not required. A standalone diffusion-native LUMEN product/API remains a separate release qualification, not a prerequisite to merging the Desktop feature.

**Existing standalone entry points (retained, not replaced)**: The repository already ships source for three distinct executable targets. `plasmd` is the original standalone PLASM daemon (`crates/plasm/Cargo.toml:16-18`); `plasmd start` loads persistent identity, starts Phase discovery and enters its event loop (`crates/plasm/src/main.rs:427-512`), but deliberately advertises no callable workload because that command does not install a signed execution handler. The standalone `compute` command executes approved local WASM and verifies its receipt; the independent library also contains admission and receipt-verification foundations (`crates/plasm/src/network/execution.rs:188-233,460-530`). `lumend` is an independent executable and reusable diffusion-worker crate, with local generation/verification and standalone trusted-peer RPC serving/forwarding (`crates/lumend/src/main.rs:135-172,479-518`, `crates/lumend/src/tunnel.rs:48-104`); it is not yet a general-purpose image-job HTTP daemon. `lucidd` embeds both libraries for first-party orchestration (`crates/lucidd/Cargo.toml:28,34`, `crates/lucidd/src/main.rs:2463-2489,2544-2568`). Standalone daemon evolution remains a valid product path. The local-only restriction describes the integrated PLASM execution surface, not the existence or purpose of the original PLASM node.

**Decision**:
- Desktop and coding agents are clients; `lucidd` owns the workload engines, policy, placement, and lifecycle. LUMEN owns diffusion-specific behavior; PLASM owns bounded WASM execution and an independent CPU pool. Text and image work share GPU exclusivity. Keep transport, identities, artifacts, manifests, events, and receipts workload-neutral. See `crates/lucidd/src/image_engine.rs:450-479`, `crates/lucidd/src/router/queue.rs:314`, `crates/lucidd/src/shard_worker.rs:476`, and `crates/lucidd/src/wasm_engine.rs:3-23`.
- Consuming capacity and providing capacity are independent choices. A consumer need not share its machine. Providing any workload is explicitly authorized by its operator, workload-scoped, default-deny, and revocable; neither an AI tool call nor network membership itself grants execution rights.
- LUMEN's development path permits explicitly enrolled Trusted Circle helpers, pinned compatible runtimes, bounded leases and budgets, and verified final output. Sharing is off by default. Executable provisioning through HTTP/IPC is disabled pending a signed distribution mechanism (`crates/lucidd/src/image_engine.rs:230,526-537`, `crates/lucidd/src/image_engine/cluster.rs:115-161`).
- PLASM's first-party execution engine is **local-only as a qualification boundary, not the destination**. It is default-disabled and requires operator-provisioned private configuration, an approved module CID and an authorized local signer. It has no remote dispatch, executable upload, module fetch, or runtime permission editing through the first-party API. CPU/resource limits, cancellation and receipt commitments apply before exposing output (`crates/lucidd/src/wasm_engine.rs:3-23`, `crates/plasm/src/config.rs:205,284-303`). Legacy standalone PLASM server behavior is not a qualified public service.
- Future Trusted Circle PLASM participation is a distinct security milestone: demonstrate explicit operator consent, approved workloads, enforced resource bounds, replay resistance, reliable revocation, privacy-preserving status and independent verification on separate physical hosts. Public/anonymous executable job provision is not approved. Public distribution of software does not grant permission for public remote computation.
- Require independent security and platform qualification before expanding exposure. Strict Ed25519 verification and rejection of weak keys are shared invariants (`crates/phase-manifest/src/manifest.rs:176-193`, `crates/phase-receipt/src/receipt.rs:90-105`). Signed receipts and placement evidence bind a reported result, not a mathematical proof of honest partial computation by an untrusted peer. Telemetry must remain metadata-only; Tor integration is not qualified for these new workloads.

**Alternatives considered**: Desktop-managed inference/runtime (rejected: bypasses unified engine lifecycle); immediate public WASM execution (rejected: insufficient qualification); permanently local-only PLASM (rejected: inconsistent with Phase's distributed-compute purpose); delaying all source integration until every public-release gate passes (rejected: blocks iteration without improving default-deny development boundary).

**Evidence and consequences**: Two physical Macs demonstrated LUMEN Qwen Image Turbo (512×512, 25+7 blocks, 500.335 s with diagnostic logging; unmodified build 1024×1024, 31+1 blocks, 255.445 s). The unmodified build refused disabled sharing, cancelled on revocation without publishing an image, remained refused, and recovered after explicit re-enable (256×256, 31+1 blocks, 52.781 s); both lab daemons stopped cleanly. The same approved local WASM fixture on the two Macs yielded identical output and SHA-256 commitments, with independently verified Ed25519 receipts. This does not demonstrate remote PLASM dispatch. Combined integration QA: 989 workspace + 75 Desktop tests passed, zero failed, eight pre-existing ignored; formatting, Clippy, Svelte checks and frontend build passed. Independent review found no critical/high development-merge blockers; remaining public-release work includes signed runtime packages, private helper transport hardening, resource/file lifecycle and crash recovery, real sidecar packaging, cross-platform/native-dialog and Tor qualification, and broader release security/claims review. Distributed FLUX editing and model fragment residency remain unqualified. No release version or public-enablement approval is implied.

**References**: `7e3547a`; [December task summary](tasks/2026-12/README.md#2026-12-06-lumen-and-plasm-development-integration-and-physical-qualification); [LUMEN evidence and design](releases/lumen/client-api-and-preview-stream.md#recorded-physical-lab-evidence-2026-12-05); [release qualification](releases/lumen/release-qualification.md).

---

### 2026-12-06: Safe, open, global compute and Phase Boot renewal

**Status**: Accepted product and architecture direction; implementation of the renewal is not yet qualified.

**Vision**: **Safe. Open. Global compute.** Access to computational power should not require surrendering control of one's data or machine. Phase is the open, workload-neutral framework; LUCID is the everyday AI workspace and managed compute engine; LUMEN enables image synthesis; PLASM enables general-purpose sandboxed computation; Phase Boot is a portable privacy-focused operating environment. These names describe distinct responsibilities, not a requirement for separate daemon fleets.

**Decision**:
- Converge on one primary headless-capable managed compute engine (`lucidd`) for text, images and WASM, with separate libraries, workload policy and resource isolation. Preserve the reusable code, execution evidence and tooling in `crates/lumend` and `crates/plasm`; retire redundant standalone *compute-serving* entry points only after an inventory, equivalent supported interfaces and a compatibility migration. Do not rename the engine or split repositories during the current LUCID release effort.
- Preserve Phase Boot and its boot-artifact/provider capabilities as a distinct product. The original `plasmd` executable also supports Phase Boot's discovery/boot workflow and the PHP SDK. Its provider adapter preserves an existing boot manifest contract (`crates/plasm/src/provider/server_adapter.rs:1-11`); boot services invoke it (`boot/rootfs/etc/systemd/system/plasmd.service:9`, `boot/initramfs/scripts/plasm-init.sh:120-126`); PHP uses the local CLI (`php-sdk/src/Transport/LocalTransport.php:29-34`). Those consumers and `phase-discover`, `phase-verify`, `phase-fetch` must not be broken by compute consolidation. Preserve existing libraries/licenses and audit any licensing implications before redistribution.
- Revitalize Phase Boot to the current Phase engine capability baseline on a parallel, separately qualified development track. Keep `boot/` in the monorepo for now; give it its own roadmap, maintainer focus, versioning/release artifacts, build/CI workflow, hardware matrix, threat model and product presence. Reconsider a separate repository only after reproducible builds and stable versioned dependencies justify it.
- The intended Boot experience is independently useful on supported hardware: verified boot media and optional netboot, read-only OS with RAM-backed ephemeral state, optional explicitly chosen encrypted persistence, local/private compute, authorized network consumption, and opt-in contribution. Preserve existing Internet/Local/Private boot compatibility while evaluating clear Private, Connected and Contributor experience policies. Do not claim Tails-equivalent amnesia/anonymity without independent qualification; never enable contribution merely because the user boots or consumes a job. Private mode and Tor interoperability remain explicit security gates. Tor connectivity is not a guarantee of confidentiality from a compute provider.
- Preserve momentum on LUCID public software distribution. Boot renewal and retirement of legacy compute entry points are follow-on tracks, not release prerequisites unless an actual shared security/compatibility defect requires a fix. Public release is distinct from public execution authorization; the accepted default-deny, approved-workload, revocation and resource-bound requirements remain in force.

**Evidence**: The original November 2025 Phase Boot work included USB/VM media, discovery, signed manifests and content fetching, kexec and a Plasm hello-job path. Historical QEMU and hardware observations are documented in [progress](progress.md#2025-11-28-real-hardware-boot---extensive-testing). The current private-mode code intends ephemeral discovery and tmpfs state (`boot/initramfs/scripts/mode-handler.sh:249-329`), but historical implementation status is not December 2026 hardware/security acceptance. The merged LUMEN/PLASM development baseline is `7e3547a` (1,064 passing Rust tests and physical LUMEN qualification); the security gates from the preceding ADR still apply.

**References**: [Mission](MISSION.md), [Phase Boot renewal roadmap](releases/boot/README.md#december-2026-renewal-roadmap), [multi-workload integration decision](#2026-12-06-multi-workload-engine-integration-opt-in-provision-and-staged-public-distribution).

---

### 2026-12-08: Three-Tier Public Pool Isolation, Total-Order Speed Elevation, Pooled GPU Telemetry & Stateless Web Gateway

**Status**: Accepted (Waves 1–3 merged on `main` at `fd34cd1`; Public Pool toggles remain strictly default-OFF until Phase B4).

**Context**:
Enabling zero-friction public access ("download LUCID or open the web chat and start chatting immediately") requires exposing open community inference without ever weakening Local / Trusted Circle privacy, preemption guarantees, or Sybil resistance.

**Decision**:
- **Strict Tier Separation & Default-OFF Consent:** Keep `public_consume_enabled` and `public_donate_enabled` strictly independent and default-OFF (`crates/lucidd/src/node_config.rs`). Preempt public jobs immediately for Local and Trusted Circle callers via `SlotQueue::acquire_preempting_public` (`crates/lucidd/src/router/queue.rs`), enforce immutable `RouteVia::PublicPool` binding, isolate public replay state (`public_replay_cache`), restrict public execution to whole-model text-only requests, and require Desktop private chats to send `X-Lucid-No-Public-Fallback: true` so private prompts/tools/history never spill over to strangers.
- **Total-Order Speed/RTT Ranking Within Reputation Bands:** Collect passive `libp2p::ping` RTT + reachability path (`Direct > DCUtR > Relayed`) in `phase-net` (`discovery/mod.rs`) and client-observed `token_chunks` throughput EWMA in `router/mod.rs`. Rank candidates with a pure total-order `CandidateRankKey` where integrity class tier, refusal-backoff status, and 10-point integrity score bands **strictly outrank** in-flight load, path, RTT, and throughput — mathematically preventing comparator cycles and preventing fast Sybils from displacing higher-reputation peers.
- **Sybil-Capped, PII-Free Pooled GPU Telemetry:** Keep `SignedCatalog` wire format unchanged (public catalogs omit `size_bytes`). Compute `public_pool_network_stats` strictly over eligible, non-quarantined public peers by matching curated starter model CIDs first or parsing conservative parameter-scale footprints (capped at `128 GiB/peer`), and enforce a 3-provider privacy floor before surfacing aggregate `median_rtt_ms` / `avg_tok_per_s`.
- **Stateless Web Chat Gateway Guardrails:** Require `--mode consume-only --ephemeral-identity` with private `0700` temporary sidecars whenever `--web-gateway-listen` is set (`crates/lucidd/src/main.rs`), enforcing SHA-256 hash-locked CSP, global (256) and per-IP (8) connection limits, 10s header/body timeouts, idle LRU rate-limit eviction, and a 5s `/health` + `/models` cache (`crates/lucidd/src/web_gateway.rs`).
- **Phase B4 Boundary:** Dedicated per-session ephemeral libp2p transport swarms for Desktop nodes that simultaneously maintain a persistent Trusted Circle identity remain gated to Phase B4 before promoting Public Pool on by default.

**Alternatives Considered**:
1. Allowing self-reported VRAM fields in public catalogs — rejected (trivially spoofable by Sybils and breaks `postcard` wire compatibility).
2. Pairwise `|score_a - score_b| <= 10` speed tie-breaking in `sort_by` — rejected (violates strict weak ordering / transitivity and can panic in Rust `slice::sort_by`).
3. Allowing Desktop private chats to fall back to Public Pool automatically when local/circle peers are offline — rejected (could leak private system prompts, custom instructions, or conversation history to strangers).

**Consequences**:
- *Positive*: Zero-friction Day-0 local starter models and zero-login browser chat with honest provenance, live pooled GPU leader graphic, faster low-RTT peer elevation, and zero regression to Local/Trusted Circle security.
- *Negative*: Desktop users opting into Public Pool prior to Phase B4 still share their node's transport PeerId at the libp2p layer (mitigated by keeping both public toggles OFF by default and clearly labeling Public Pool sessions pseudonymous; stateless web gateways are fully ephemeral today).

**References**: `fd34cd1`; [public-access-and-open-network-plan.md](plans/public-access-and-open-network-plan.md); [261208_public-access-3waves.md](tasks/2026-12/261208_public-access-3waves.md); [projectRules.md](projectRules.md#cross-model-audit--hardening-protocol).

---

### 2026-12-26: Web chat pictures load from their source, and LUCID does not filter them

**Status**: Principle accepted by the user; the feature is parked and no code is written.

**Context**: Visitors to the web chat may ask to see a picture. Sending pictures through our gateways would put what people look for on our servers.

**Decision**:
- The visitor's browser loads pictures straight from the source, never through a LUCID gateway.
- LUCID does not censor. Where a source offers safe search, it is the visitor's choice.
- The page says plainly that the source sees the visitor, and that chat text passes through a LUCID gateway and a volunteer's computer.
- Wikipedia is the first source, because it needs no key.

**Alternatives Considered**:
1. A picture proxy on the gateways — rejected by the user.
2. Always-on strict filtering — rejected by the user.

**Consequences**: The page's CSP must allow each picture source by name. Each source sees the visitor's address.

**References**: [261226_v0310-release-and-web-chat.md](tasks/2026-12/261226_v0310-release-and-web-chat.md).

---

## Superseded Decisions

- The 2026-05-29 separate-process requirement is superseded for first-party LUMEN integration by the 2026-12-06 ADR above. Its workload-domain separation and standalone compatibility goals remain valid.

---

## Future Decisions to Make

### Pending
- **Bootstrap defaults and fleet policy**: Default-domain opt-out/override behavior, DNS rotation, and minimum multi-region/provider inventory
- **Configuration format**: TOML vs YAML vs JSON
- **Log format**: JSON logs vs structured text
- **Reputation evolution**: Multi-peer adversarial/load acceptance, Sybil/collusion policy, and any future evidence exchange remain open

### Deferred
- **zk-SNARK proofs**: Wait for production workloads (Phase 3)
- **GPU passthrough**: Wait for WGPU maturity
- **Multi-threaded WASM**: Wait for WASM threads standardization

---

**Decision log format adapted from Architecture Decision Records (ADR) pattern.**
