# Models, Ollama import and sharing your GPU

LUCID offers one-click SHA-256-verified starter model downloads, discovers existing local GGUF models without copying or modifying them, lets you opt in to serving specific models to your Trusted Circle (or the default-OFF Public Community Pool), and can download verified models peer-to-peer with exact-offset resume.

## One-click verified Starter Text & Vision models (`v0.3.0`)

Brand-new installs with zero local models do not need to hunt for GGUF files manually. Inside the unified **Models (`Text | Images`)** modal or directly on the empty Chat welcome screen, LUCID recommends a hardware-appropriate starter pack across tiers (Small/Fast, Balanced Text+Vision with companion `mmproj`, and Power MoE):

- **Compile-time SHA-256 & GGUF verification:** Every starter download streams over HTTPS strictly from allowlisted HuggingFace origins (`huggingface.co`, `*.huggingface.co`, `*.hf.co`), enforces exact byte length + SHA-256 + GGUF header checks, holds advisory `.tmp` locks through atomic rename, and re-verifies pinned CIDs on startup hydration.
- **Instant hot-import & cancel:** Downloads stream directly into `<artifact_dir>/starter-models/` with live progress and instant cancellation, then hot-import straight into Chat with zero restart. In Tor mode, clearnet starter downloads fail closed.

## Automatic read-only model discovery

When `lucidd probe` or LUCID Desktop inspects your machine, it performs a strictly read-only scan of standard locations (skipping symlinks and dotfiles, verifying the 4-byte `GGUF` magic header, capped at 64 models and depth 4):

- **Ollama:** `~/.ollama/models/manifests` and `~/.ollama/models/blobs` (parses JSON manifest layer `application/vnd.ollama.image.model`)
- **LM Studio:** `~/.lmstudio/models` and `~/.cache/lm-studio/models`
- **Local LUCID folders:** `~/Models`, `<data_local_dir>/lucidd/models`, `<data_local_dir>/lucid/models`, plus any folders you explicitly add in `node.toml` or Desktop's **+ Add model folder** button

> [!IMPORTANT]
> Folder validation fails closed on relative paths, `..`, symlinks, system roots (`/`, `/etc`, `/usr`, `/System`, `/Library`, `/proc`, `/sys`, `/dev`), `$HOME` root, and sensitive directories (`.ssh`, `.gnupg`, `.aws`, `.kube`, `.docker`, Keychains, `.config/phase`, `.config/lucidd`).

## Fast restarts without re-hashing large models

Importing a 27 GB GGUF file hashes the entire file once to verify its `ModelCid`. On subsequent restarts (for example, when changing the **Context Window** or saving **Cluster** helpers), LUCID does **not** make you wait to re-hash unchanged multi-gigabyte files:

- **Signed GGUF hash cache:** `lucidd` stores an Ed25519-signed local metadata cache (`<alias-replay-state>.gguf-hashes-v1.json`) keyed on each file's canonical path, size, read-only status, modification time, and—on macOS/Linux—device, inode, and `ctime` (or `creation_time` on Windows).
- **Tamper-safe invalidation:** Any byte change, file replacement, or signature mismatch automatically invalidates the cache entry and falls back to a full SHA-256 re-hash.
- **Immediate `/api/tags` on startup:** Installed and cached models are served immediately by `/api/tags` on startup so Open WebUI, Pi, and OpenCode never stall waiting for remote DHT lookups.

## Installing or pinning the `llama.cpp` runtime

To run GGUF models locally, LUCID uses a SHA-256-pinned `llama.cpp` release (`b12977` on current releases):

- **Desktop app:** Clicking **Provide…** or **Set up runtime** prompts for explicit confirmation (`confirm_permission: true`), then either pins an already-installed `llama-server` binary or downloads the official pinned archive for your hardware (`macos-arm64-metal`, `linux-x86_64-cuda`, `linux-x86_64-vulkan`, `linux-x86_64-cpu`, `linux-aarch64-cpu`, or `windows-x86_64-vulkan`). On Windows, LUCID uses the Vulkan build for AMD Radeon (including APUs such as Strix Halo), Intel Arc and NVIDIA GPUs without `nvidia-smi`, detected from the display-adapter registry and the driver's `vulkan-1.dll`.
- **Verification:** Downloads require HTTPS, enforce a 320 MiB cap, verify exact SHA-256 **before** extracting, inspect every `tar` entry for traversal, extract into a mode-`0700` directory, and record `llama_server_binary` and `llama_server_sha256` in `node.toml`.
- **Tamper detection:** On every startup, `lucidd` re-hashes the configured `llama-server` binary and refuses to start the worker if the SHA-256 does not match (probe status reports `"tampered"`).

## Opting in to share your GPU

Sharing is off by default (`providing_enabled = false` in `node.toml`).

- **Desktop app:** Select a local model and click **Provide…**. You are asked to confirm before LUCID records the model in `approved_provide_models`, hot-imports its verified GGUF blob into the content catalog, updates `policy.toml` (`serve_models`), and advertises its signed record on the Kademlia DHT. Click **Stop Providing** at any time to revoke.
- **CLI (manual operator mode):**
  ```bash
  lucidd \
    --mode worker \
    --worker llama-cpp \
    --model-dir ~/Models \
    --llama-server-binary /absolute/path/to/llama-server
  ```

Even when Trusted Circle sharing is enabled, only peers you explicitly invite (or list in `policy.toml`'s `authorized_submitters`) can run jobs on your machine. Contributing idle GPU capacity to the **Public Community Pool** (`public_donate_enabled = false` by default) is a separate opt-in toggle that accepts strictly whole-model text-only requests and is immediately preempted whenever your own local chats or Trusted Circle peers need the GPU. Whole models that fit on a single GPU stay advertised to the Public Pool even when unloaded; multi-GPU pooled cluster models (`public_donate_cluster_models = true`) are advertised only while already loaded and warm across your cluster so public users cannot trigger cold multi-GPU swaps or LAN hydration storms (see [Trusted Circle sharding](trusted-circle-sharding.md#sharing-a-pooled-cluster-model-with-the-public-pool-warm-only-rule) and [Operator policy and safety controls](operator-policy.md)).

## Peer-to-peer model pull and resume

If a circle peer advertises a model with `--serve-model-content` enabled (off by default so serving inference never silently donates upload bandwidth), you can pull the verified weights directly over `/phase/blob/1.0.0`:

- **Desktop app:** Select a network model and click **Download Locally (P2P)**.
- **CLI / HTTP API:**
  ```bash
  curl -N http://127.0.0.1:11434/api/pull \
    -H "Content-Type: application/json" \
    -d '{"model": "qwen2.5-7b-q4"}'
  ```

Pin an exact content hash or publisher if an alias is ambiguous (ambiguous aliases fail closed with `409 Conflict` rather than picking arbitrarily):

```bash
curl -N http://127.0.0.1:11434/api/pull \
  -H "Content-Type: application/json" \
  -d '{"model": "qwen2.5-7b-q4", "cid": "<64-hex-sha256>", "publisher": "<peer-id>"}'
```

How pull safety and resume work:

1. **Signed alias resolution:** Resolves `SignedAliasRecord` from the DHT with monotonic sequence rollback and equivocation detection.
2. **Staging & exact-offset resume:** Downloads into `blobs/.staging/<aa>/<cid>.part` in 1–64 KiB chunks. If interrupted, the next pull requests `BlobStreamRequest { offset: existing_partial_len }` and resumes from the exact byte offset.
3. **Failover & commit verification:** Tries up to 8 providers (15-minute per-provider timeout, 1-hour total deadline). Before publishing to immutable read-only `blobs/<aa>/<cid>.bin`, `ArtifactStore::commit_staged_blob` checks the whole-file SHA-256 against the expected `ModelCid`. On mismatch, the corrupt partial is deleted and the next provider retries cleanly from offset `0`.
