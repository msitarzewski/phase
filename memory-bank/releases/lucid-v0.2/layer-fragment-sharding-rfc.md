# RFC: Peer-Held, Content-Addressed Layer Fragments for WAN and Huge-Model Slice Quorums

**Status:** Draft. The F1 prototype is implemented: a pure-Rust fragment layout, manifest, seal and sign/verify in `crates/lucidd/src/shard_plan.rs`, with unit tests. F2 and F3 are proposals.
**Date:** 2026-11-29
**Branch:** `feat/layer-fragments-rfc`
**Extends:** Wave 4 Discrete Slice Quorum (`490eb74`), [shardworker-adr.md](./shardworker-adr.md), [content-plane.md](./content-plane.md)
**Related:** [privacy-inference-rfc.md](./privacy-inference-rfc.md), [reputation-and-redundant-verification.md](./reputation-and-redundant-verification.md)

---

## 1. Summary

Wave 4 slices a model across a trusted circle with stock `llama.cpp` `ggml-rpc` over the Noise tunnel `/phase/shard-rpc/1.0.0`. The coordinator holds the whole GGUF, and on a cold load `llama-server` pushes each helper's layer weights through that tunnel. On a LAN this is fast and needs no repackaging. Over a WAN, the coordinator's uplink becomes the bottleneck for every helper at once. A 70B Q4 split onto three helpers takes about **88 minutes** to cold-load over a 50 Mbps uplink (§4).

This RFC adds **virtual byte-range fragments** of the *original, unmodified* GGUF:

- **Fragment kinds.** The header, the shared non-layer tensors, and one fragment per transformer block.
- **Content addressing.** Each fragment is addressed by the SHA-256 of its exact bytes.
- **Manifest.** A coordinator-signed `ModelFragmentManifest` pairs the fragments 1:1 with the `SliceQuorumPlan`.

The recommended path keeps stock `llama.cpp` and adds no fork:

| Phase | What | `llama.cpp` change | Win |
|---|---|---|---|
| **F1** (this branch) | Fragment layout, byte-range planner, seal (one forward pass: the parsed header is the hashed header, bound to `ModelCid`), Ed25519 sign/verify that accepts only sealed manifests | none | Foundation |
| **F2** | Helpers prefetch their fragments from peers or an origin, verify SHA-256, and **pre-seed a lucidd-owned, read-only `ggml-rpc` tensor cache**. Stock `llama-server` then gets `SET_TENSOR_HASH` hits, so the coordinator pushes only the 2–6 % of bytes in tensors ≤ 10 MiB. | none | WAN cold load drops ~11× for 70B (88 → ~8 min), ~4× for 27B |
| **F3** (gated) | Pipeline-stage runner over the existing `/phase/shard-stage/1.0.0` with hop-to-hop activations | partial-model load (fork or new runner) | Models larger than the coordinator's disk; lower WAN per-token and prefill latency for ≥ 2 helpers |

On a LAN nothing changes: §4 shows that a fragment prefetch through the coordinator's own link never beats the push it replaces.

**A security issue in what is on main today** was found while researching this RFC (§6.1). The managed helper runs `ggml-rpc-server -c` with one writable cache shared by every enrolled coordinator. That cache is keyed by FNV-1a-64, and `ggml-rpc` loads cached files without verifying them. Any enrolled coordinator can therefore plant weights that another coordinator later loads. F2's verified read-only store closes this, and §6.1 lists interim mitigations.

> Correction to the brief: `ShardStageRequest` lives in `phase-net` (`crates/phase-net/src/protocol.rs:759`), and the stage receipt in `lucidd` (`crates/lucidd/src/shard_plan.rs:577`). Neither is in `phase-protocol`.

---

## 2. Current state (what the code does today)

### 2.1 Slice planning (coordinator)

| Step | Where |
|---|---|
| The quorum engine inspects each verified local GGUF `verified_model_dir/{cid}.gguf` with the bounded pure-Rust parser | `crates/lucidd/src/cluster/quorum.rs:914-958` (`RegistryModels`, call at `:928`) |
| The layer/KV-sized discrete-slice plan; slice boundaries are `layer_boundary(i) = ⌊i·L/N⌋` | `crates/lucidd/src/shard_plan.rs:329` (`plan_slice_quorum`), `:307` (`layer_boundary`) |
| The plan fingerprint commits to the CID, context, KV format and each device's `(peer, layer range)` | `crates/lucidd/src/shard_plan.rs:311` (`slice_fingerprint`) |
| Engine planning over live, single-GPU helper offers | `crates/lucidd/src/cluster/quorum.rs:1247-1293` (`plan_model`), `:843` (`ready_plan`) |
| `--tensor-split` with the output slot added to the coordinator | `crates/lucidd/src/cluster/quorum.rs:142-183` (`ActiveSlicePlan::launch_tensor_split` at `:168`) |
| Worker spawn gating and repack policy | `crates/lucidd/src/cluster/quorum.rs:439` (`spawn_plan`), `:777` (`reevaluate`), `:80` (`IDLE_REPACK_AFTER`) |

### 2.2 Weight transport (`ggml-rpc` through the Phase tunnel)

| Step | Where |
|---|---|
| One loopback proxy per helper PeerId; a tunnel opens only after a `ggml-rpc` HELLO | `crates/lucidd/src/worker_llama/rpc_peers.rs:1-51`, `:659` (`is_ggml_rpc_hello`), `:310` (`bind_subset`) |
| **Relayed circuits cannot carry a weight upload.** They are byte- and time-limited, so RPC tunnels need a direct connection. | `crates/lucidd/src/worker_llama/rpc_peers.rs:48-50` |
| Provider admission: enrolled coordinator, live `cluster_enabled`, no manual pause, re-checked every 250 ms | `crates/lucidd/src/shard_worker.rs:467` (`make_opt_in_inbound_shard_rpc_handler`) |
| The managed `ggml-rpc-server -c` and its cache directory: **shared by every enrolled coordinator, not size-bounded** | `crates/lucidd/src/shard_worker.rs:947-964`, `LLAMA_CACHE` at `:1301` |

`ggml-rpc` cache semantics. I read these from the upstream source at the **pinned tag `b12651`** (`ggml/src/ggml-rpc/ggml-rpc.cpp`, `tools/rpc/rpc-server.cpp`) and cross-checked them against a local `b9590` checkout:

- **Client (`rpc_use_hash_cache`).** The client tries `RPC_CMD_SET_TENSOR_HASH` first only when three conditions hold:
  - the server advertised hashing in HELLO, which it does only when it was started with `-c`;
  - the write is over `HASH_THRESHOLD = 10 MiB`;
  - the destination buffer's usage is `GGML_BACKEND_BUFFER_USAGE_WEIGHTS`.
- **Hash.** The hash is **FNV-1a-64** over the bytes the client would send, sent with the tensor and offset but **no size**. On a hit the client sends nothing more.
- **Model loader.** With `mmap` (the default; lucidd never passes `--no-mmap`), the loader calls `ggml_backend_tensor_set(cur, data, 0, ggml_nbytes(cur))` once per tensor (`src/llama-model-loader.cpp`, `b9590`). The hashed bytes are therefore the tensor's exact GGUF bytes `[data_offset + offs, +nbytes)`. Gate M1 (§9) re-verifies this on `b12651` before F2 code depends on it.
- **Server write (`set_tensor` with the cache flag).** The server writes `$LLAMA_CACHE/rpc/<016x fnv64>`. It overwrites any existing file and never checks the write for errors.
- **Server load (`set_tensor_hash` / `get_cached_file`).** The server loads the named file **without re-hashing it**, and the loaded size is **the file's**. The only bounds check is against the destination buffer, not the tensor.
- **Concurrency.** The server serves one client at a time (`rpc_peers.rs:50-51` relies on this).

### 2.3 Content plane and range serving

| Capability | Where |
|---|---|
| `/phase/blob/1.0.0`: workload-neutral, opaque 32-byte content ID, opaque ≤ 4 KiB metadata, resume `offset` (no length), 64 KiB chunks | `crates/phase-net/src/protocol.rs:427-452`, validator `:529` |
| Outbound blob stream API | `crates/phase-net/src/discovery/mod.rs:2019` (`open_blob_stream`) |
| LUCID serves **only installed, verified `ModelCid`s**; no peer supplies paths or offsets beyond the resume cursor | `crates/lucidd/src/content/mod.rs:561-580` (`blob_stream_handler`), `:1582` (`serve_blob`) |
| `ModelCid` = SHA-256 of the whole weight file | `crates/lucidd/src/registry/mod.rs:198-202` |
| HTTP `Range:` (206, `Content-Range`, `X-Artifact-Hash`) on `/blobs/<prefix>/<hex>.bin` | `crates/phase-artifact-server/src/server.rs:330` (`parse_range`), `:358` (`serve_artifact_with_range`), `:514` (`blob_handler`), route `:216` |

### 2.4 Pipeline stages (unused by Wave 4)

| Capability | Where |
|---|---|
| `/phase/shard-stage/1.0.0`: bounded opaque plan (≤ 256 KiB), input/output payload (≤ 8 MiB), receipt | `crates/phase-net/src/protocol.rs:734-760` |
| Signed partition plans from a ready slice plan; chained stage receipts with input/output activation commitments | `crates/lucidd/src/shard_plan.rs:461` (`to_shard_partition_plan`), `:577-592`, `:896` (`verify_composite_shard_chain`) |
| Tier 2 is fail-closed | `crates/lucidd/src/shard_plan.rs:629`, `:834` (`verify_shard_plan`) |

---

## 3. Fragment representation: virtual byte ranges vs repacked per-layer GGUFs

| Property | **Virtual byte ranges of the original GGUF** (chosen) | Repacked per-layer GGUF files |
|---|---|---|
| Zero-repackaging UX | Yes. The file the user installed is the only artifact. | No. A packer must emit and publish new files per model. |
| Seeder disk | 0 extra bytes. Every holder of the verified GGUF can serve every fragment. | Second copy per seeder, or seeders must hold fragments specifically |
| Tensor alignment | Exact by construction: fragments keep the original offsets, which the parser checks as ggml does: each tensor starts exactly where the previous one's padded payload ends, in tensor-table order (`shard_plan.rs:1381`). Padding belongs to no fragment. | Must re-base offsets and re-pad per file; a deterministic, pinned packer is needed to get stable digests |
| Metadata / header sharing | One header fragment `[0, data_offset)` with the full metadata and tensor table, shared by all participants | The header is duplicated in every fragment. Tokenizer arrays alone are often several MB per copy. |
| Content addressing | SHA-256 of the concatenated exact ranges per fragment; per-layer granularity, so a replan reuses held layers | SHA-256 per file; any packer change re-addresses everything |
| Binding to `ModelCid` | Sealed in one pass over the CID-verified file (§5.3) | Needs a separate mapping from packed files back to the CID |
| Stock `llama.cpp` | F2 needs no file at all: the helper only seeds the RPC tensor cache | Stock `llama.cpp` cannot load a GGUF missing most `blk.*` tensors either way |
| Stage runner (F3) | Reads its tensors via the header's tensor table from a local sparse store | Can mmap a standalone file |

**Decision: virtual byte ranges.** If an F3 runner ever needs a standalone GGUF, it can materialize one locally from verified fragments as a derived, never-addressed artifact. Pre-packaged per-layer GGUF fragments with hop-to-hop activations correspond to option (b) in §5 plus repackaged distribution; we take the distribution win without the repackaging.

---

## 4. LAN vs WAN cold-load crossover

### 4.1 Assumptions (stated, not measured)

| Symbol | Value | Basis |
|---|---|---|
| LAN goodput `U` | 110 MB/s | 1 GbE TCP (~117 MB/s) minus Noise/yamux overhead |
| WAN uplink goodput `U` | 5.9 MB/s | 50 Mbps at ~94 % |
| Helper fragment fetch `D` | 35 MB/s or 110 MB/s | ~300 Mbps residential downlink, or gigabit, from an origin or other seeders (**not** the coordinator) |
| RTT | 0.5 ms LAN, 40 ms WAN | |
| FNV-1a hashing | ~1 GB/s | upstream source comment ("hashing is slow (~1 GB/s)") |
| NVMe read `R_disk` | ~3 GB/s | |
| SHA-256 | ~1.5 GB/s per stream | `sha2` with ARMv8/SHA-NI; overlapped with any fetch slower than that |

| Model (Q4_K_M) | File | Layers | Per layer | Shared (embd + out) | `n_embd` | Tensors ≤ 10 MiB per layer (never hash-cached) |
|---|---|---|---|---|---|---|
| 27B (Gemma-3-27B geometry) | ≈ 16.5 GB | 62 | ≈ 0.247 GB | ≈ 1.16 GB (tied Q6_K) | 5376 | `attn_k` 6.2 MB + `attn_v` 6.2–9.0 MB + norms ≈ **14 MB (≈ 5.7 %)** |
| 70B (Llama-3.3-70B) | ≈ 42.5 GB | 80 | ≈ 0.513 GB | ≈ 1.45 GB | 8192 | `attn_k` 4.7 MB + `attn_v` 4.7–6.9 MB + norms ≈ **11 MB (≈ 2.1 %)** |

The two scenarios:

- **S27:** one helper holds 31 of 62 layers, so `B` = 7.7 GB goes to the helper. Residual `rB` = 0.43 GB; 155 hashed tensors.
- **S70:** three helpers hold 60 of 80 layers, `b_i` = 10.3 GB each, so `B` = 30.8 GB. Residual `rB` = 0.66 GB; 300 hashed tensors.

### 4.2 Model

- **Cold push (today):** `T_cold = B/U + H + n·RTT`. `H` is the coordinator's FNV pass over the hashed bytes, which it pays because `-c` is on.
- **Warm `-c` cache (today, same layers on the same helper):** `T_warm = rB/U + H + (1−r)B/R_disk + n·RTT`.
- **F2 (seeded cache):** `T_F2 = max_i(b_i/D_i) + T_warm`. Prefetch runs in parallel per helper; verify and seed are overlapped with the fetch.

The `H` and `n·RTT` terms cancel, so **F2 wins iff** `max_i(b_i/D_i) + (1−r)B/R_disk < (1−r)B/U`. The break-even coordinator uplink is therefore:

`U* = (1−r)·B / (max_i(b_i/D_i) + (1−r)·B/R_disk)`

A helper that **already holds** its fragments has `b_i/D_i = 0`. Per-layer addressing makes that the normal case after the first load, so seeding then always wins.

### 4.3 Results

| Cold load | S27 LAN | S27 WAN | S70 LAN | S70 WAN |
|---|---|---|---|---|
| `ggml-rpc` push, empty cache (today) | **77 s** | **22.0 min** | **5.2 min** | **87.7 min** |
| `ggml-rpc`, warm `-c` cache, unchanged layers (today, best case) | 14 s | 89 s | 46 s | 2.7 min |
| F2, `D` = 35 MB/s | 84 s (from coordinator; no gain) | **5.1 min (4.3×)** | 5.4 min (from coordinator; no gain) | **7.6 min (11.5×)** |
| F2, `D` = 110 MB/s | n/a | **2.7 min (8.3×)** | **2.3 min (2.2×)** with 3 independent LAN seeders | **4.3 min (20×)** |
| Break-even uplink `U*` at `D` = 35 MB/s | ≈ 262 Mbps | | ≈ 794 Mbps | |

**Rule of thumb:** with *k* equal helpers, fragments beat the push once the coordinator's uplink is slower than the helpers' combined fetch bandwidth, roughly `U < k·D`.

- One helper on a 300 Mbps downlink wins below ~260 Mbps of coordinator uplink.
- Three helpers win below ~0.8 Gbps.

On a LAN where the coordinator is the only holder, the prefetch travels the same link the push would, so F2 must not be used. The F2 policy (§7) evaluates `U*` from measured `U` and `D` and prefers the push in that case. **The LAN zero-repackaging path stays exactly as it is.**

### 4.4 Steady state: activation hops (why F3 is a separate decision)

| Network floor per decoded token | k = 1 | k = 3 |
|---|---|---|
| `ggml-rpc` star (coordinator relays every boundary): ≥ `k·RTT` | 0.5 ms LAN / **40 ms WAN** | 1.5 ms LAN / **120 ms WAN** (≤ 8.3 tok/s) |
| Hop-to-hop chain (F3): `(k+1)·RTT/2` | 0.5 ms / 40 ms | 1.0 ms / **80 ms WAN** (≤ 12.5 tok/s) |

Decode traffic per token is only 21 KiB (27B) or 32 KiB (70B) of f32 hidden state, so on a WAN latency dominates, not bandwidth. Prefill is different. A 2048-token prompt is a 42 MiB (27B) or 64 MiB (70B) f32 activation batch per boundary:

- **Star:** moves it `2k` times. 70B with k = 3 on 50 Mbps uplinks is ≈ 68 s, unpipelined.
- **Chain:** moves it `k+1` times. That is ≈ 46 s unpipelined, or ≈ 12–15 s with micro-batch pipelining. The 8 MiB `ShardStage` payload cap means 256-token f32 micro-batches at `n_embd` 8192.

With one helper the two topologies are equal; F3 pays off only for k ≥ 2 over a WAN. The measured LAN result in [shardworker-adr.md](./shardworker-adr.md) (sliced gemma-4-12B at 21.3 tok/s) is compute-bound. The WAN figures above are network lower bounds that Gate M2 must measure.

---

## 5. Runtime execution paths

| | **(a) Stock `ggml-rpc` + verified cache seeding (F2)** | **(b) Pipeline-stage runner over `/phase/shard-stage/1.0.0` (F3)** |
|---|---|---|
| `llama.cpp` changes | None. Uses `SET_TENSOR_HASH` as shipped in `b12651`. | Partial-model load plus hidden-state input/output at a layer range: a fork of `llama.cpp`, or a new `ggml`-based runner |
| Coordinator disk | Whole GGUF (unchanged) | Header + shared + its own blocks |
| WAN cold load | Prefetch; the residual 2–6 % is still pushed | Prefetch only |
| Decode network floor | `k·RTT` | `(k+1)·RTT/2` |
| Prefill activation traffic | `2k` boundary transfers | `k+1`, pipelinable |
| Attack surface on helpers | The pinned, SHA-256-verified `ggml-rpc-server` behind the enrolled-peer bridge (unchanged) | A new model runtime parsing peer-supplied activations (bounded by `ShardStage` limits) |
| Maintenance | Re-verify cache semantics on each pinned-build bump (Gate M1) | Carry a fork across a fast upstream (`b9590` → `b12651` in under six months) or own a runtime |
| Tier-2 hook | The coordinator holds all weights and sees every boundary activation, so it can recompute any helper slice for sampled tokens | Needs a verifier that holds each stage's fragments; receipts already commit to boundaries (`shard_plan.rs:577-592`) |

**Recommendation: (a) now, (b) only behind the F3 gates (§9).** (a) delivers the WAN distribution win with zero `llama.cpp` changes and keeps every Wave 4 guardrail.

A small upstream contribution to `ggml-rpc` is worth offering in parallel: carry the expected size in `SET_TENSOR_HASH` and reject a cached file of another length, with an optional SHA-256/BLAKE3 key. It is a "cache-aware extension" without a fork. lucidd's controls in §6 do not depend on it landing.

### 5.1 F1 data model (implemented)

| Item | Where |
|---|---|
| The tensor table records each tensor's exact extent and layer | `crates/lucidd/src/shard_plan.rs:1083` (`GgufTensorExtent`); recorded in `read_gguf_tensor_table` (`:1366`, classification `:1415`, data offset `:1447`) |
| Tensor-table rules match ggml's `gguf_init_from_reader` at `b12651`: `general.alignment` must be a `u32` power of two; each offset must equal the running padded size in table order (no reordering, no gaps); names are unique and shorter than `GGML_MAX_NAME` (64) | `crates/lucidd/src/shard_plan.rs:1242`, `:1381`, `:1025` |
| The header reader is generic over its source; when sealing it hashes every byte it consumes, including skipped metadata, and never seeks | `crates/lucidd/src/shard_plan.rs:1094` (`GgufHeaderReader`), `:1169` (`open_gguf_file`), `:1189` (`read_gguf_header`) |
| `FileByteRange`, `FragmentTensor`, `FragmentKind { Header, Shared, Block{layer} }`, `LayerFragmentSpec` (ranges, tensors, `byte_len`, optional `sha256_hex`, `content_id()`) | `crates/lucidd/src/shard_plan.rs:1653-1724` |
| `GgufFragmentLayout` (plan-independent; `has_digests()` proves nothing) and the proof types `SealedGgufFragmentLayout` (`manifest_for(plan)`) and `SealedFragmentManifest`, neither constructible outside the module nor deserializable | `crates/lucidd/src/shard_plan.rs:1726-1796` |
| `inspect_gguf_fragment_layout` (header only), `seal_gguf_fragment_layout` (one forward pass), `hash_fragment_streams` | `crates/lucidd/src/shard_plan.rs:1798-1985` |
| `SliceFragmentSpec` (per discrete slice, coalesced ranges), `AssignmentFragments` (1:1 with `SliceQuorumPlan::assignments`), `ModelFragmentManifest` | `crates/lucidd/src/shard_plan.rs:1987-2037` |
| `build_fragment_manifest(layout, plan)` (bounds every count before allocating), `validate()`, `digest()`, `assignment_fragments(i)` | `crates/lucidd/src/shard_plan.rs:2039-2358` |
| `SignedModelFragmentManifest`, `sign_fragment_manifest(signer, SealedFragmentManifest)`, `verify_fragment_manifest(signed, trusted_coordinator_key)` | `crates/lucidd/src/shard_plan.rs:2369-2414` |

Invariants that `validate()` enforces on any received manifest:

- **Caps first.** Layer, slice, assignment and tensor counts are checked against `MAX_GGUF_LAYERS`, `MAX_MODEL_SLICES`, `MAX_SHARD_STAGES` and `MAX_GGUF_TENSORS` before any per-item work.
- **Header.** The header fragment is exactly `[0, data_offset)`.
- **Tensor extents.** Every shared or block fragment lists real tensor extents of its own kind:
  - in ascending order;
  - aligned to `general.alignment`;
  - inside the file;
  - its ranges are exactly those extents, coalesced only where exactly adjacent.
- **Names.** Tensor names are unique across the manifest and shorter than `GGML_MAX_NAME`.
- **Tiling.** In offset order, the tensors tile the data section the way ggml requires of a tensor table: each starts where the previous padded payload ends. This also means no byte belongs to two fragments.
- **Slices.** Slices match `layer_boundary` for `required_slices`.
- **Assignments.** Assignments tile the slices contiguously with the coordinator last, and each `fragment_bytes` matches its layers, plus the header and shared tensors for the coordinator.

Two further properties are built in:

- **Plan binding.** `build_fragment_manifest` refuses a plan that is not ready, whose fingerprint does not recompute, that is for another CID, or whose boundaries differ from the layout's layers. `required_slices` is not covered by the plan fingerprint, so its range is checked against the layout before it sizes anything.
- **No PeerIds.** The manifest names no PeerIds. The plan fingerprint commits to them without listing them, so helpers do not learn the rest of the circle (a unit test asserts this).

### 5.2 Digest and signature

- **Fragment digest.** Plain SHA-256 of the fragment's content stream, which is the concatenation of its ranges. That is directly usable as a `/phase/blob/1.0.0` `content_id` and verifiable by whoever receives the stream.
- **Manifest digest.** SHA-256 over `phase/lucid-fragment-manifest/v1 ‖ 0x00 ‖ JSON`. It reuses `domain_digest` (`shard_plan.rs:986`), the same construction as signed shard plans. A golden test pins it, so any wire-format change must bump `FRAGMENT_MANIFEST_SCHEMA_VERSION`.
- **Signatures.** Ed25519 by the coordinator's `NodeIdentity`. `verify_fragment_manifest` checks against the key the helper already trusts (its enrolled coordinator), never the key the envelope carries. `sign_fragment_manifest` takes only a `SealedFragmentManifest`, which only `SealedGgufFragmentLayout::manifest_for` builds, so a caller cannot sign digests it merely claims (a `compile_fail` doctest pins this).

### 5.3 Binding fragments to `ModelCid`

`ModelCid` is a flat SHA-256 of the whole file, so a helper holding one fragment cannot check that fragment against it. The binding comes instead from `seal_gguf_fragment_layout`:

1. It opens the file once and reads it strictly forward, never seeking.
2. It parses the header and tensor table while hashing every byte it consumes, including metadata it skips.
3. It continues from the end of the tensor table to the end of the file, feeding the whole-file hasher and each fragment's hasher.
4. It **fails unless the whole-file digest equals the CID**.

Because nothing is read twice, the header bytes the layout was parsed from are exactly the bytes hashed into the CID check. A file swapped between parsing and hashing cannot pass with a forged layout (a regression test serves different bytes after any seek). Digests and extents therefore only ever come from bytes that are the CID's revision. Trust then flows through the coordinator's signature, which is correct for Tier 1. A third-party-verifiable alternative is a Merkle "CID v2" (for example a BLAKE3/bao or SHA-256 tree) published with the model; it is out of scope here (§10).

Cost: seal reads the file once and runs two SHA-256 streams, about 1 GB/s on a single core, so ≈ 45 s for 42 GB. It runs once per CID on `spawn_blocking`, and the result is kept in memory; layouts are immutable per CID. A layout written to disk reloads as a plain `GgufFragmentLayout`, so it must be sealed again before it can back a signature. Real files: an 84 MB `nomic-bert` GGUF (12 layers, 112 tensors) and a 21 GB `qwen35moe` Q4_K_M (40 layers, 733 tensors, 11 MB header) both satisfy the tensor-table rules (`real_gguf_fragment_layout_tiles_its_data_section`, opt-in). Release-build seal throughput is still Gate M3.

---

## 6. Security boundaries

### 6.1 Finding in the current Wave 4 helper (independent of fragments)

**What.** `shard_worker.rs:956-964` and `:1301` give the single managed `ggml-rpc-server -c` one writable cache shared by every coordinator enrolled on that helper. The `b12651` server behaves as described in §2.2:

- it names cache files by FNV-1a-64 of uploaded bytes;
- it overwrites existing files;
- it later loads a file by name alone, with no content check and no size check against the request.

**Attack.** An enrolled coordinator A crafts a weights tensor X over 10 MiB whose FNV-1a-64 equals that of tensor Y in a model that coordinator B loads on the same helper. A uploads X. The helper stores X under Y's name. When B loads, B's `SET_TENSOR_HASH(fnv(Y))` hits, and X is written into B's weights buffer. Because the length comes from the file and is bounded only by the buffer, X can also overwrite neighbouring tensors. B then serves corrupted or backdoored output under the `trusted-circle-sharded` label.

**Feasibility.** FNV-1a-64 is not second-preimage resistant. Its per-byte step is invertible, so a meet-in-the-middle over the last eight bytes of X costs about 2^32 work, well within commodity hardware.

**Scope.** This needs an enrolled coordinator (a Tier-1 insider) sharing a helper with the victim coordinator. A single-operator circle has no cross-tenant exposure. The cache is also unbounded on disk (already documented at `:962-963`).

**Interim mitigations**, until F2's store lands:

1. One managed server per admitted coordinator key, each with its own `LLAMA_CACHE` directory.
2. Run without `-c` on helpers that more than one coordinator has enrolled.

### 6.2 F2 verified fragment store (helper side)

- **Store.** Content-addressed under lucidd's private cache (`0700`): `fragments/<sha256>/<tensor-index>`. Files are `0400` and written only by lucidd. The received stream is hashed while it is written to a temporary file; lucidd renames it into place only when the hash equals the digest in a manifest that verified against the enrolled coordinator's key. Tensor boundaries come from the manifest, so the store keeps one file per tensor and there is no second copy.
- **`ggml-rpc` view per coordinator.** `rpc-views/<coordinator-key>/rpc/<016x fnv64>` is a hard link per tensor over 10 MiB from that coordinator's verified manifests. The view directory is made `0500` once populated:
  - The server's cache writes then fail silently, which `b12651` tolerates (Gate M1 confirms it), so neither uploads nor FNV collisions can change a verified entry.
  - If two genuine tensors collide in one view, the second is not linked and is uploaded instead.
  - One managed server per coordinator (`LLAMA_CACHE` = its view) prevents cross-coordinator `GET_TENSOR` readback of private fine-tunes, and matches the server's single-client model.
- **Quota and eviction.** An operator setting (default: min(64 GiB, 25 % of free space)). Fragments referenced by the helper's latest accepted manifest are pinned; others are evicted least-recently-used, with view links removed first. An idle-time scrub re-hashes files at most once per configured period.

### 6.3 No prompt or metadata leakage in fragment traffic

- **Request contents.** A request carries only a fragment content ID and empty `metadata` (`protocol.rs:444-452`). It carries no prompt, job ID, alias, or the PeerIds of other participants.
- **Timing.** Prefetch is driven by plan changes (seconds to minutes) and never by requests, so fetch timing does not track user prompts.
- **Server-side ranges.** A serving node maps a fragment ID to byte ranges using **its own** sealed layout of a CID it has installed and verified (extending `content/mod.rs:561-580`). Requester-supplied manifests or offsets never select bytes beyond the resume cursor, which rules out arbitrary-range reads.
- **Sources.** Tier-1 fetches use only the coordinator, other enrolled peers of the same circle, or the public origin for public models. A serving peer learns "this peer wants layers L of model M" and nothing about requests.
- **Telemetry.** Counts and bytes only (prefetched bytes, seed hit ratio), with zero PeerIds and zero IPs, consistent with `QuorumTelemetry` (`quorum.rs:204`).
- **Manifests stay off the DHT.** Manifests and offers travel point-to-point over Noise only.
- **phase-net stays workload-neutral.** Fragment IDs are opaque 32-byte content IDs, and phase-net carries no model, ggml or llama names and keeps `#![deny(unsafe_code)]` (`crates/phase-net/src/lib.rs:3`).

### 6.4 Tier 1 vs Tier 2

- **Tier 1** (this RFC): enrolled peers, a coordinator-signed manifest pinned to the enrolled key, SHA-256-verified fragments, a read-only verified cache, and unchanged Wave 4 admission and gates.
- **Tier 2** stays **fail-closed** (`shard_plan.rs:629`, `:834`). Fragments make *distribution* verifiable (right weights). They do not make *computation* verifiable (right math), and they do not address *privacy*: boundary activations reveal prompt content (see [privacy-inference-rfc.md](./privacy-inference-rfc.md)). Any Tier-2 path still needs:
  - TOPLOC-style activation commitments with a cross-hardware tolerance study ([shardworker-adr.md](./shardworker-adr.md));
  - probabilistic recompute. Under (a) the coordinator can do that recompute itself because it holds the full weights.

---

## 7. Integration plan

**F2a, coordinator:**

1. `cluster/quorum.rs:914-958`: next to `inspect_gguf_shard_spec` (`:928`), run `seal_gguf_fragment_layout` once per CID on `spawn_blocking` and keep the `SealedGgufFragmentLayout` in memory. A copy persisted beside the content catalog can speed up planning, but signing needs a fresh seal.
2. `cluster/quorum.rs:843` / `:1247`: on a ready plan that uses helpers, call `SealedGgufFragmentLayout::manifest_for` then `sign_fragment_manifest`, and carry the result in `ActiveSlicePlan` (`:142`).
3. Delivery: per helper, send `(signed manifest, assignment index)` point-to-point. Either add a request to the existing capacity-offer exchange or add a workload-neutral `/phase/fragment-plan/1.0.0` request-response. The bytes stay opaque to phase-net, and nothing goes to the DHT.
4. Load policy in `spawn_plan` (`:439`): while helpers prefetch, report `NotReady("fragments prefetching")`, but only when the §4.2 inequality predicts a win from measured `U` and `D` (or from fragments the helper already holds). Otherwise use the push exactly as today.
5. Planner affinity: a helper's signed capacity offer may list the fragment bytes it holds per CID, and `plan_slice_quorum` breaks ties toward helpers that already hold their layers.

**F2a, helper:** in `shard_worker.rs`:

1. Verify the manifest against the enrolled coordinator key.
2. Fetch each missing fragment:
   - over `Discovery::open_blob_stream` (`discovery/mod.rs:2019`) from the coordinator or enrolled seeders;
   - or for public models, over HTTP `Range` from an origin such as `phase-artifact-server` (`server.rs:330`, `:358`, `:514`).
3. Stream-hash each fragment into the store (§6.2).
4. Build the coordinator's view and run that coordinator's managed server with `LLAMA_CACHE` set to the view (`:1268-1301`).

**F2b, serving:** `content/mod.rs:561`. Accept a content ID that is a fragment digest of a sealed layout of an installed CID, and serve its concatenated ranges with the existing resume semantics and serve gates.

**F3** (gated):

- Stage requests and responses over `protocol.rs:734-760`.
- Plans from `SliceQuorumPlan::to_shard_partition_plan` (`shard_plan.rs:461`).
- Receipts verified by `verify_composite_shard_chain` (`:896`).
- Fragments from the same manifest; the stage runner reads its tensors via the header fragment's tensor table.

---

## 8. Test evidence (F1)

`cargo test -p lucidd --lib shard_plan::` runs 18 tests (10 existing, 8 new) plus one opt-in real-file test. Most use a synthetic three-layer GGUF v3 fixture with distinct bytes in every tensor, `0xee` in the alignment gaps, and shared tensors placed between blocks. A `compile_fail` doctest (`cargo test -p lucidd --doc shard_plan`) shows a `SealedFragmentManifest` cannot be built outside the module.

| Test | Proves |
|---|---|
| `fragment_layout_covers_every_tensor_exactly_once_without_overlap` | Golden absolute ranges; the header is the exact file prefix; only exactly adjacent tensors coalesce; every tensor appears once at its exact extent; the only uncovered bytes are the two padding gaps; a block with no tensors fails closed |
| `manifest_pairs_one_to_one_with_a_ready_slice_plan` | Assignments match the plan 1:1 (layers, slice counts, coordinator last); golden per-slice ranges, including cross-layer coalescing; byte totals; `assignment_fragments`; no PeerIds in the JSON; waiting, stale-fingerprint and other-CID plans are refused; 11 targeted corruptions are each rejected by `validate()`; a duplicate name, an overlong name, and a gap in the data section are each rejected by their own check |
| `sealed_fragment_digests_match_sha256_of_the_exact_file_bytes` | Every fragment digest equals SHA-256 of the exact concatenated fixture bytes; the result does not depend on read chunking (7-byte trickle reader) or on resuming mid-header with the prefix pre-hashed; skipped metadata is hashed; uppercase CIDs normalize; a wrong CID, a same-size one-bit change, or a truncation yields no digests |
| `manifest_digest_is_deterministic_and_binds_every_range` | Same digest across rebuilds and JSON round-trips; golden digest; the digest changes with the plan, any range, or any fragment digest |
| `signed_manifest_verifies_only_for_the_trusted_coordinator` | Verifies for the pinned coordinator key, including after JSON round-trip; rejects another signer, a relabeled key, a wrong trusted key, a tampered range, and swapped fragment digests |
| `sealing_hashes_the_header_it_parsed_without_rewinding` | A same-size forged header (two layers' norms swapped) served until the first seek, then the genuine bytes: sealing never seeks, hashes the forged header, and fails the CID check; the honest file seals the genuine layout |
| `gguf_alignment_tensor_order_and_names_follow_ggml` | Default and `u32` alignments accepted; `u64`, `u16` and `i32` alignment types, 48 and 0 rejected; a reordered tensor table and a gap rejected though nothing overlaps; duplicate names and 64-byte names rejected, 63-byte names accepted |
| `manifest_construction_bounds_counts_before_allocating` | A plan whose fingerprint still matches but claims three billion slices, or 17 devices, is refused before any per-slice allocation; received manifests with oversized slice or assignment counts are refused up front |
| `real_gguf_fragment_layout_tiles_its_data_section` (ignored; `LUCID_FRAGMENT_GGUF=…`, optional `LUCID_FRAGMENT_SEAL=1`) | A real GGUF's tensors tile its data section; sealing it reproduces the inspected layout |

---

## 9. Gates

| Gate | Before | Pass criteria |
|---|---|---|
| **M1: `b12651` cache semantics** | Any F2 code | On one helper with an 8B GGUF: (i) each weights tensor over 10 MiB triggers exactly one `SET_TENSOR_HASH`; (ii) each cache file's bytes equal `[data_offset + offset, +nbytes)` of the GGUF, and its name is their FNV-1a-64, so lucidd can derive names from fragments; (iii) with a `0500` view directory, uploads still succeed, nothing is written, and the server keeps serving; (iv) per-tensor round trips during a warm load are counted |
| **M2: WAN measurements** | F2 default-on; F3 decision | `netem` at 50 Mbps / 40 ms between two machines: cold push, warm, and seeded load times within ±25 % of §4.3; decode tok/s for k = 1 and 2; 2k-token TTFT |
| **M3: seal throughput** | Sealing on first plan | Seal 16 GB and 42 GB files on Apple Silicon and x86 within 2× of the §5.3 estimate, off the async runtime |
| **F3-1 latency** | F3 | Measured WAN decode for k ≥ 2 misses its target, and the chain model predicts ≥ 1.5× gain; or prefill TTFT is dominated by star traffic |
| **F3-2 demand** | F3 | Circles need models larger than any coordinator's disk (for example 405B Q4 ≈ 243 GB) |
| **F3-3 maintainability** | F3 | Upstream `llama.cpp`/`ggml` exposes layer-range execution, or a small patch is accepted upstream. Otherwise a fork has a named owner and CI that rebases it on every pinned-build bump. |
| **Tier 2** | Any untrusted slicing | The approved partial-compute verification ADR, plus the privacy gate |

---

## 10. Open questions

1. **Multi-file GGUFs** (`split.count > 1`) are rejected today (`shard_plan.rs:1238`). Fragments of split models need a layout per file, plus a cross-file CID binding.
2. **NAT.** The RPC session itself still needs a direct connection (`rpc_peers.rs:48-50`). Prefetch from an origin removes the weight upload but not that requirement, so WAN helpers depend on DCUtR succeeding.
3. **Origin fallback for public models:** which origins to use, their rate limits, and the requester's IP exposure to the origin. Is opt-in per circle enough?
4. **Merkle CID v2**, for fragments verifiable without a coordinator signature (a prerequisite for open Tier-2 seeding).
5. **Delivery channel for the per-helper `(manifest, assignment index)` envelope:** an extension of the capacity-offer exchange, or a new request-response protocol.
