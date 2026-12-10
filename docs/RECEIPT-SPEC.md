# Phase Receipt Specification (`SignedReceipt` v1)

This document specifies the signed execution receipt that Phase workers return for every job. It also lists the checks LUCID runs before it calls a reply *verified*. It is written from the code:

- `crates/phase-receipt` (Apache-2.0) defines the envelope.
- `crates/phase-protocol` defines LUCID's `JobResult` payload and the output commitment.
- `crates/lucidd/src/router/mod.rs` and `crates/lucidd/src/public_guard.rs` define the binding checks, verification states and Public Pool routing rules.

If this document and the code ever disagree, the code is authoritative. Please [open an issue](https://github.com/msitarzewski/phase/issues).

| | |
|---|---|
| Schema version | `schema_version: 1` (`phase_receipt::SCHEMA_VERSION`, `crates/phase-receipt/src/receipt.rs:19`) |
| Signing domain | `phase-receipt:v1:` (`phase_receipt::SIGNING_DOMAIN`, `crates/phase-receipt/src/receipt.rs:16`) |
| Signature | Ed25519, checked with `verify_strict`; weak (small-order) public keys are rejected |
| Canonical form | JSON with object keys sorted lexicographically at every depth and no whitespace |

---

## 1. Verification Matrix

A verified receipt answers *who* produced a reply, *for which request*, and *whether the bytes arrived intact*. It does not say *how* the reply was computed. The six rows below are the complete list of claims.

| Property | Status | What is actually checked | Code |
|---|---|---|---|
| **Provider identity** | ✅ **Proven** | `worker_pubkey` verifies the signature under Ed25519 `verify_strict`, with weak keys rejected. The key must also derive to the exact libp2p `PeerId` the job was dispatched to, so nobody can relay someone else's valid receipt. | `receipt.rs:79` `verify()`; `router/mod.rs:3815` `verify_peer_receipt_evidence` |
| **Request binding** | ✅ **Proven** | `job_id` and `result.job_spec_hash` must both equal the manifest hash of the `SignedManifest` this node signed and sent. That hash is `SHA-256("phase-manifest:v1:" ‖ canonical envelope)`. Remote manifests expire after at most 15 minutes and may lead the verifier's clock by at most 5 minutes. | `router/mod.rs:3815`; `phase-manifest/src/manifest.rs:24-27,256` |
| **Response integrity** | ✅ **Proven** | The verifier replays the SHA-256 commitment chain over the chunks it actually received, which must arrive in contiguous order from `seq` 0. The result must equal the signed `output_commitment`, the chunk counts must match, and the signed `JobResult` must equal the stream's terminal result exactly. Any added, dropped, reordered, altered or truncated output fails. | `phase-protocol/src/commitment.rs:43`; `router/mod.rs:3815` |
| **Canary admission** | ✅ **Proven**, per provider × model CID and for a limited time | Before any user chat reaches a Public Pool stranger, the stranger must answer a secret-derived probe for that exact model CID, at temperature 0 and with a verified receipt. A pass qualifies the stranger for 6 hours, and an integrity strike on later traffic revokes it at once. This proves the provider answered a fresh, unpredictable challenge correctly. It does **not** prove that later replies come from the same model. | `public_guard.rs:772` `CanaryConfig`; `router/mod.rs:2228` `ensure_public_canary_qualified`; `router/mod.rs:2595` |
| **Hardware TEE / ZK weight attestation** | ❌ **Not proven** | Nothing attests which weights, quantization, sampler or hardware produced the tokens. There is no enclave quote and no zero-knowledge proof of inference. A provider could sign honest-looking output from a different or smaller model. | — |
| **Volunteer non-logging** | ❌ **Not proven** | The serving peer must read your prompt in plaintext to run it, and nothing technical stops it from keeping a copy. The same applies to the operator of any web gateway you use. Keep sensitive prompts local (`X-Lucid-Local-Only: true`). | [SECURITY.md](../SECURITY.md#known-honest-limits-out-of-scope-for-false-expectation-reports) |

---

## 2. Envelope (wire format)

A receipt is JSON. The struct is `SignedReceipt<T>` (`crates/phase-receipt/src/receipt.rs:40`). For LUCID inference, `T` is `phase_protocol::JobResult`.

```json
{
  "schema_version": 1,
  "result": {
    "job_spec_hash": [17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17],
    "output_commitment": [22,178,159,30,193,112,36,25,113,119,8,162,9,223,118,60,121,190,238,232,122,67,208,85,92,182,182,140,15,127,232,68],
    "output_chunk_count": 3,
    "completion": "stop",
    "resumption": null,
    "metrics": { "total_duration_ms": 812, "prompt_tokens": 14, "completion_tokens": 3, "extra": {} }
  },
  "job_id": "1111111111111111111111111111111111111111111111111111111111111111",
  "worker_pubkey": "2152f8d19b791d24453242e15f2eab6cb7cffa7b6a5ed30097960e069881db12",
  "signature": "fac4259db199766f2153abdedd7adad3b230f51b000d943dfa408cfe7a8a8a5a7dabf3097a48cd5ecd7e36f8c7618b4161f78075af4ea0bfae5907bfac5e4204",
  "completed_at": "2026-12-10T12:00:00Z"
}
```

This is a real receipt signed by `phase-receipt` with a **test-only** key (see [§7](#7-test-vector)). It verifies byte for byte.

| Field | Type | Meaning |
|---|---|---|
| `schema_version` | integer | Must be exactly `1`. Any other value, including `0`, is rejected *even when the signature is valid*. |
| `result` | object (`T`) | The workload result. The receipt crate treats it as opaque. For LUCID it is `JobResult` ([§4](#4-lucid-payload-jobresult)). |
| `job_id` | string, 64 lowercase hex characters | 32-byte job identifier. In LUCID it is the dispatched `SignedManifest`'s `manifest_hash()`. |
| `worker_pubkey` | string, 64 hex characters | The worker's 32-byte Ed25519 public key. Its libp2p `PeerId` is `PeerId::from(ed25519 public key)`. |
| `signature` | string, 128 hex characters | 64-byte Ed25519 signature over the signed bytes ([§3](#3-signed-bytes)). |
| `completed_at` | string, RFC 3339 UTC | When the worker finished. Serialized by `chrono` with a `Z` suffix, plus fractional seconds only when they are non-zero (3, 6 or 9 digits, e.g. `…:00Z`, `…:00.123Z`, `…:00.123456789Z`). |

---

## 3. Signed bytes

```text
message   = "phase-receipt:v1:" || canonical_json(envelope)
envelope  = { "completed_at", "job_id", "result", "schema_version" }   (values copied from the receipt)
signature = Ed25519-Sign(worker secret key, message)
```

- **Canonical JSON** (`crates/phase-receipt/src/canonical.rs:17`): convert to a JSON value, sort object keys lexicographically by UTF-8 bytes at every depth, keep array order, and serialize with no whitespace. Strings use `serde_json` escaping: raw UTF-8, with only `"`, `\` and control characters escaped.
- **`worker_pubkey` and `signature` are not inside the envelope.** The key is bound because it is the key the signature must verify under. Substituting another key fails verification (`receipt.rs` test `wrong_worker_pubkey_fails_verification`).
- **Domain separation:** the domain `phase-receipt:v1:` differs from `phase-manifest:v1:` (manifests) and `phase-protocol:v1:commitment` (output chains). A signature made for one can never be replayed as another.
- **Copy `completed_at` verbatim.** Rebuild the envelope from the receipt's own JSON values and never reformat the timestamp.

The canonical message for the example above, after the 17-byte domain prefix (561 bytes in total, SHA-256 `4611257eb95673c8078a97d83c7c4d1aad07a1c235ae07d4c87369fd1c727f30`):

```text
phase-receipt:v1:{"completed_at":"2026-12-10T12:00:00Z","job_id":"1111111111111111111111111111111111111111111111111111111111111111","result":{"completion":"stop","job_spec_hash":[17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17,17],"metrics":{"completion_tokens":3,"extra":{},"prompt_tokens":14,"total_duration_ms":812},"output_chunk_count":3,"output_commitment":[22,178,159,30,193,112,36,25,113,119,8,162,9,223,118,60,121,190,238,232,122,67,208,85,92,182,182,140,15,127,232,68],"resumption":null},"schema_version":1}
```

---

## 4. LUCID payload: `JobResult`

Defined at `crates/phase-protocol/src/job_spec.rs:445`.

| Field | JSON type | Meaning |
|---|---|---|
| `job_spec_hash` | array of 32 integers (0–255) | LUCID requires it to equal the dispatched manifest hash. **This is an array of integers, not hex.** That is serde's default for `[u8; 32]`, so interoperable verifiers must canonicalize it as an array. |
| `output_commitment` | array of 32 integers | Final value of the output commitment chain ([§5](#5-output-commitment)). |
| `output_chunk_count` | integer | Number of output chunks folded into the chain; catches truncation. |
| `completion` | string | `stop`, `length`, `cancelled`, `error` or `tool_calls`. Partial (`cancelled`) output is still signed and verifiable. |
| `resumption` | object or `null` | Optional KV-cache resumption token. |
| `metrics` | object | `total_duration_ms`, `prompt_tokens`, `completion_tokens`, `extra`. These are signed, but they are **self-reported by the worker** and must never be trusted for correctness. |

---

## 5. Output commitment

`CommitmentAccumulator` (`crates/phase-protocol/src/commitment.rs:43`) is an append-only SHA-256 chain over the streamed `OutputChunk`s:

```text
state_0 = SHA-256("phase-protocol:v1:commitment")
state_n = SHA-256(state_{n-1} || u64_be(seq_n) || u32_be(len(kind_n)) || kind_n || u32_be(len(data_n)) || data_n)
```

Chunks are folded in delivery order, and `seq` must run 0, 1, 2, … with no gaps (`router/mod.rs` `verified_peer_receipt_from_events`). For text, `kind` is `"token"` and `data` is the UTF-8 token text. The worker signs once per stream, not once per chunk. That still gives the guarantee above: no chunk can be added, dropped, reordered or modified without breaking the final signature.

For the example receipt, the chunks are `(0, "token", "Hello")`, `(1, "token", " world")` and `(2, "token", ".")`. They produce `output_commitment` = `16b29f1ec1702419717708a209df763c79beeee87a43d0555cb6b68c0f7fe844` (hex) and `output_chunk_count` = `3`.

---

## 6. Verification procedure

### 6.1 Envelope check (any `SignedReceipt<T>`)

`SignedReceipt::verify()` (`crates/phase-receipt/src/receipt.rs:79`) runs, in order:

1. `schema_version == 1`, else `UnsupportedSchema`.
2. `worker_pubkey` decodes to 32 bytes, is a valid Ed25519 point and is **not weak**, else `BadPublicKey`.
3. `signature` decodes to 64 bytes, else `BadSignature`.
4. Rebuild the message ([§3](#3-signed-bytes)) and run `verify_strict(message, signature)`, else `BadSignature`.

### 6.2 LUCID binding checks (remote replies)

A remote reply is reported as `receipt-verified` only if `verify_peer_receipt_evidence` (`crates/lucidd/src/router/mod.rs:3815`) passes every step below:

1. The receipt is present. A peer that returns none is `Unverifiable` and is never upgraded.
2. It decodes as `SignedReceipt<JobResult>` with `schema_version == 1`.
3. The envelope check in §6.1 passes.
4. `job_id` equals the manifest hash this node dispatched.
5. `worker_pubkey` derives to the `PeerId` the job was dispatched to.
6. The terminal result's `job_spec_hash` and the receipt's `job_spec_hash` both equal the manifest hash.
7. The replayed chunk count equals the terminal `output_chunk_count`.
8. The replayed commitment equals the terminal `output_commitment`.
9. The receipt's `result` equals the terminal `JobResult` exactly.

### 6.3 Reference code

Rust (this is the API LUCID uses):

```rust
use phase_protocol::JobResult;
use phase_receipt::SignedReceipt;

let receipt: SignedReceipt<JobResult> = serde_json::from_slice(&bytes)?;
receipt.verify()?; // schema, weak-key rejection, verify_strict over the canonical message
assert_eq!(receipt.job_id_bytes(), Some(manifest_hash)); // bind to *your* request
```

Python, for interoperability testing. It needs the `cryptography` package and was checked byte for byte against the Rust signer. Its Ed25519 verification is not the same as `verify_strict`, so it does **not** reject weak keys. Treat the Rust path as normative.

```python
import hashlib, json
from cryptography.hazmat.primitives.asymmetric.ed25519 import Ed25519PublicKey

def signing_message(receipt: dict) -> bytes:
    envelope = {k: receipt[k] for k in ("schema_version", "result", "job_id", "completed_at")}
    canonical = json.dumps(envelope, sort_keys=True, separators=(",", ":"), ensure_ascii=False)
    return b"phase-receipt:v1:" + canonical.encode("utf-8")

def verify_signature(receipt: dict) -> None:
    if receipt["schema_version"] != 1:
        raise ValueError("unsupported schema_version")
    key = Ed25519PublicKey.from_public_bytes(bytes.fromhex(receipt["worker_pubkey"]))
    key.verify(bytes.fromhex(receipt["signature"]), signing_message(receipt))  # raises InvalidSignature

def replay_commitment(chunks):  # iterable of (seq, kind: str, data: bytes) in delivery order
    state, count = hashlib.sha256(b"phase-protocol:v1:commitment").digest(), 0
    for seq, kind, data in chunks:
        if seq != count:
            raise ValueError("chunk sequence gap or reorder")
        k = kind.encode("utf-8")
        state = hashlib.sha256(state + seq.to_bytes(8, "big") + len(k).to_bytes(4, "big") + k
                               + len(data).to_bytes(4, "big") + data).digest()
        count += 1
    return state, count
```

`json.dumps(..., sort_keys=True, separators=(",", ":"), ensure_ascii=False)` matches the Rust canonical form for receipts. `JobResult` contains no floating-point numbers, so there is no float formatting to diverge.

---

## 7. Test vector

> [!WARNING]
> The secret key below is public and exists only for testing verifiers. Never use it for anything else.

| Input | Value |
|---|---|
| Ed25519 secret seed | 32 bytes of `0x42` |
| `worker_pubkey` | `2152f8d19b791d24453242e15f2eab6cb7cffa7b6a5ed30097960e069881db12` |
| `job_id` / `job_spec_hash` | 32 bytes of `0x11` |
| Output chunks | `(0,"token","Hello")`, `(1,"token"," world")`, `(2,"token",".")` |
| `completed_at` | `2026-12-10T12:00:00Z` |
| Signed message SHA-256 | `4611257eb95673c8078a97d83c7c4d1aad07a1c235ae07d4c87369fd1c727f30` |
| `signature` | `fac4259db199766f2153abdedd7adad3b230f51b000d943dfa408cfe7a8a8a5a7dabf3097a48cd5ecd7e36f8c7618b4161f78075af4ea0bfae5907bfac5e4204` |

A correct verifier accepts the receipt in [§2](#2-envelope-wire-format) as is. It must reject the receipt after any single-field change, for example `output_chunk_count: 4` or `completed_at` one second later.

---

## 8. Verification states reported to clients

The node that **consumed** a reply checks its receipt and reports the result. Two vocabularies are in use.

### 8.1 Daemon headers and NDJSON (`VerificationState`)

These are the `X-Lucid-Verification` response header and the terminal NDJSON field `x_lucid_verification` (`crates/lucidd/src/public_guard.rs:573`). Parsing fails closed: a repeated, padded or unknown value becomes `unknown`, never `local`.

| Value | Meaning | Routes that can earn it (`earned_on`, `public_guard.rs:617`) |
|---|---|---|
| `local` | This machine ran the reply. | `local` |
| `receipt-verified` | Every §6.2 check passed for this reply. | `trusted-circle`, `trusted-circle-sharded`, `public-pool` |
| `canary-qualified` | The Public Pool provider holds a current canary pass for this model CID, but this reply's own receipt was still pending when the stream ended. This is weaker than `receipt-verified`. | `public-pool` only |
| `spot-checked` | Receipt verified **and** an operator-enabled redundant check agreed (`--redundant-verification-permille`, off by default). Only Trusted Circle routes run redundant checks. A public prompt is never copied to a second stranger. | `trusted-circle`, `public-pool` |
| `unknown` | Anything else: missing, failed or unverifiable receipts, unknown routes. | any |

A claim a route could not have earned is downgraded to `unknown` (`ollama/mod.rs:1631`).

### 8.2 Web gateway SSE (`verification` in the terminal frame)

The stateless web gateway (`crates/lucidd/src/web_gateway.rs`, `enum Verification`) maps the daemon value into snake_case and **never upgrades** pending, unknown or missing receipts:

| Gateway value | Comes from |
|---|---|
| `receipt_verified` | `receipt-verified`, or the legacy `x_lucid_receipt_verified: true` |
| `canary_qualified` | `canary-qualified` |
| `spot_checked` | `spot-checked` |
| `unverified` | everything else, plus any stream that errors, times out, exceeds the output cap or ends without a terminal frame |

A browser trusts whoever runs the gateway to report this honestly, because the gateway's own consume-only node performs the checks. Run your own node, or your own gateway ([community-infrastructure.md](community-infrastructure.md)), to verify for yourself.

---

## 9. Routing rules that keep verification meaningful

### 9.1 Public Pool: no silent multi-stranger failover

- A public route is bound to exactly one provider: `RouteVia::PublicPool { peer_id }` with an **empty** `fallback_peers` list (`router/mod.rs:142`, `router/mod.rs:1563`).
- "Exactly one stranger receives a prompt, even on failure" (`router/mod.rs:1924`). A failed public chat is reported as failed. It is not quietly re-sent to another stranger, and it is never spot-checked against a second stranger.
- Public routes accept whole-model text-only jobs: no tools, images, GPU sharding, blob pulls or WASM.
- Before a stranger receives any user chat, it must hold a canary pass for that model CID (`CanaryAdmission::permits_user_chat`, `public_guard.rs:881`). Probes never carry user content.
- Canary budgets (`CanaryConfig::default`, `public_guard.rs:789`): 5 probes per provider and model per hour, 64 probes per node per hour, a 6-hour qualification, a 2-minute probe timeout, at most 1,024 tracked pairs, and a 512-token probe output cap. A wrong answer, refusal, garbage reply or wrong model is an integrity strike (`public_guard.rs:853`). Any later integrity strike revokes all of that provider's qualifications (`router/mod.rs:2595`).
- When the web gateway's `"model": "auto"` selection is active, it only decides where a *new* turn goes. A prompt that has already been dispatched is never re-sent. A busy or failed model is cooled down for later turns only.

### 9.2 Trusted Circle: ranked failover

- `RouteVia::Peer { peer_id }` carries the remaining authorized peers in ranked order as `fallback_peers`. They are tried only if the primary fails **before any output** is delivered.
- The fallback list is re-filtered at execution time to Trusted Circle peers only: "Never silently downgrade a trusted route to a stranger" (`router/mod.rs:1955`).
- Candidates are ordered by the pure, total-order `CandidateRankKey` (`router/mod.rs:448`), by these keys in turn:
  1. integrity class tier
  2. refusal backoff
  3. 10-point integrity score band
  4. in-flight load
  5. connection path (Direct > DCUtR > Relayed)
  6. 50 ms RTT band
  7. observed throughput, then TTFT
  8. exact RTT, then exact scores, then `PeerId` text

---

## 10. Versioning

- Verifiers accept `schema_version == 1` only (`receipt.rs:79`). Any change to the envelope shape must bump `SCHEMA_VERSION`, and a v1 verifier rejects an unknown version (`UnsupportedSchema`) rather than misreading it.
- The payload type `T` can evolve on its own, but every field of `T` is signed. Adding a field to `JobResult` changes the canonical bytes, so old and new verifiers must agree on the struct.

See also [SECURITY.md](../SECURITY.md), [site/help/cryptography-and-receipts.md](../site/help/cryptography-and-receipts.md) and [community-infrastructure.md](community-infrastructure.md).
