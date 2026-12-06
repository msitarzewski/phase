# LUMEN CLI research prototype

This independent crate is an experimental text-to-image worker and
Phase RPC lab, with no Desktop or lucidd integration. It uses the existing
signed manifest, streaming worker interface, content-addressed artifact store,
and signed receipt. The workspace version is inherited for development; a
LUMEN product version and application license still require a product decision.

## Desktop direction

The planned first-party experience is a native image tool in LUCID Chat,
including direct `/image`, model choice, inline results and reference-image
editing, while this crate remains an independent CLI/daemon. The
[Desktop integration design](../../memory-bank/releases/lumen/client-api-and-preview-stream.md#first-party-desktop-integration-design)
records the implementation stages and acceptance criteria.

## Build and local generation

```bash
cargo build --offline -p lumend
LUMEND="$PWD/target/debug/lumend"
```

Use a trusted absolute path to stable-diffusion.cpp's sd-cli and a full model
checkpoint with an independently obtained SHA-256. The initial tested upstream
release is [master-1195-f036d77](https://github.com/leejet/stable-diffusion.cpp/releases/tag/master-1195-f036d77).
Its macOS arm64 ZIP had SHA-256
`58cecd47f311c3f9f631481103088360df01aa0d11dc3aaea9b57f8861efc79a`.
The local executable from that archive had SHA-256
`50f8c00289ca35a957462f733441abde6276c58769661c907961aaeb8cd00b3c`.
Verify the entire runtime distribution as well as its executable; LUMEN trusts
the operator's local files and linked libraries.

The tested [SD 1.5 checkpoint](https://huggingface.co/stable-diffusion-v1-5/stable-diffusion-v1-5/blob/451f4fe16113bff5a5d2269ed5ad43b0592e9a14/v1-5-pruned-emaonly.safetensors)
has SHA-256 `6ce0161689b3853acaa03779ec93eafe75a02f4ced659bee03f50797806fa2fa`.

```bash
# Set these to approved, verified local files.
SD="$PWD/target/lumen-lab/runtime-local/sd-cli"
MODEL="$PWD/target/lumen-lab/model.safetensors"
STATE="$PWD/target/lumen-lab/state"
SD_SHA=50f8c00289ca35a957462f733441abde6276c58769661c907961aaeb8cd00b3c
MODEL_SHA=6ce0161689b3853acaa03779ec93eafe75a02f4ced659bee03f50797806fa2fa

"$LUMEND" devices --runtime "$SD" --runtime-sha256 "$SD_SHA"

"$LUMEND" generate \
  --runtime "$SD" --runtime-sha256 "$SD_SHA" \
  --model "$MODEL" --model-sha256 "$MODEL_SHA" --state-dir "$STATE" \
  --prompt 'A sunlit Copenhagen railway station, architectural photography, golden hour' \
  --width 512 --height 512 --steps 12 --seed 42 --backend MTL0

# Use the run path printed in the result.
"$LUMEND" verify --state-dir "$STATE" --run "$RUN_PATH"
```

The worker signs a manifest and verifies the model's digest before starting
sd-cli. It decodes the PNG under fixed bounds, commits the exact PNG to the
artifact store, emits a committed artifact reference and signs the terminal
result. The separate verify command checks the manifest, expected local
signing identity, receipt, reference and actual image bytes. Each run saves
manifest.json, receipt.json and, on success, artifact.json and image.png
inside a private state directory. Ctrl-C requests cancellation and terminates
the backend. The timeout bounds backend execution. The prototype supports
one image, up to 1024 × 1024, up to 50 steps, Euler ancestral / discrete,
and an operator-selected seed and per-device VRAM budget. The full-checkpoint SD 1.5 profile retains Euler ancestral / discrete; the split profiles below use their own reviewed sampling parameters.

The prompt appears in the local process arguments, manifest and potentially
image metadata. Diagnostic mode can expose prompts in backend logs. The run
directory and identity must be treated as private. This is a local operator
tool, not an anonymous image service.

## Modern split-component models

The pinned stable-diffusion.cpp runtime supports the two distilled model
families recorded in the local inference benchmark. These profiles load
the standalone denoiser, text encoder and VAE from operator-selected files.
The signed image manifest binds the SHA-256 of every component and the model
profile. Legacy SD 1.5 manifests remain byte-compatible.

- `--profile flux3-klein`: Euler, CFG 1.0, model-specific schedule and 16 steps by default.
- `--profile qwen-image-2.1-turbo`: Euler, CFG 1.0 and the fixed 8-step
  `qwen-image-2.1-turbo` sigma schedule. Other step counts are refused.

The local ComfyUI model inventory can be reused read-only. Example (set
each SHA-256 from a trusted inventory or a deliberate local measurement):

```bash
"$LUMEND" generate \
  --runtime "$SD" --runtime-sha256 "$SD_SHA" --state-dir "$STATE" \
  --profile qwen-image-2.1-turbo \
  --model "$DENOISER" --model-sha256 "$DENOISER_SHA" \
  --text-encoder "$TEXT_ENCODER" --text-encoder-sha256 "$TEXT_ENCODER_SHA" \
  --vae "$VAE" --vae-sha256 "$VAE_SHA" \
  --prompt 'A sunlit Copenhagen railway station, architectural photography' \
  --width 1024 --height 1024 --steps 8 --seed 42 \
  --backend MTL0 --max-vram-gib 24
```

The profile names constrain sampling, whereas the component hashes bind
the exact local weights. A qualifying run must still confirm the backend
can load and execute those weights. The prototype does not download models
or modify the ComfyUI installation.

### Engine-managed distributed placement (development)

`lucidd` owns the image execution boundary; its `image_engine` module
embeds the worker library. The existing CLI remains a diagnostic harness.
For the pinned stable-diffusion.cpp revision **f036d77** and GGML
**5db9ef67837ac4595b7d1470ef8070bf6c69b0f3**, apply the two reproducible
patches before building:

```sh
patch -d "$SD_SOURCE" -p1 < crates/lumend/lab/placement-v1.patch
patch -d "$SD_SOURCE" -p1 < crates/lumend/lab/rpc-budget-v1.patch
cmake -S "$SD_SOURCE" -B "$SD_SOURCE/build" -DCMAKE_BUILD_TYPE=Release   -DSD_RPC=ON -DSD_METAL=ON -DSD_OPENSSL=OFF -DSD_WEBP=OFF -DSD_WEBM=OFF   -DSD_BUILD_SHARED_LIBS=ON -DSD_BUILD_SHARED_GGML_LIB=ON
cmake --build "$SD_SOURCE/build" --target sd-cli -j 8
BIN="$SD_SOURCE/build/bin"
clang++ -std=c++17 -O2 -DGGML_MAX_NAME=160 -I "$SD_SOURCE/ggml/include"   crates/lumend/lab/rpc-helper.cpp -L "$BIN" -lggml -lggml-base -lggml-rpc   '-Wl,-rpath,@loader_path' -o "$BIN/lumen-rpc-helper"
"$BIN/sd-cli" --lumen-placement-version
"$BIN/lumen-rpc-helper" --lumen-helper-version
```

The exact-placement patch rejects missing/nonmatching Qwen block ranges or
devices, rather than shifting work silently. The helper patch independently
caps aggregate RPC-managed buffers across the bounded sockets in one lease.
These are explicit development-build components, not signed release assets.
Both devices use existing Phase discovery and authentication; only upgraded,
explicitly image-enabled peers may accept the leased service. FLUX and SD
1.5 distributed placement are not qualified. The reproducible isolated
two-node test is `crates/lumend/lab/engine_smoke.py`; invoke with
`--help` for paths and memory budget parameters. Cross-physical-host
qualification is a separate release gate.

### Managed Desktop invocation and reference editing

`generate --events` emits newline-delimited JSON progress and a final result.
The default pretty-printed CLI result remains unchanged. Use
`--cancel-on-stdin-eof` when a parent process owns the child's stdin lifeline.
`--prompt-file <file>` accepts a bounded UTF-8 prompt instead of placing the
prompt in argv. The diffusion subprocess also receives its prompt via a
private temporary file. Raw diagnostics are opt-in and cannot be combined
with the machine-readable event stream.

FLUX.3 Klein accepts a single verified PNG reference (at most 2048 × 2048
and 16 MiB). In addition to the normal profile and model pin arguments, pass:

```sh
--reference-image "$REFERENCE_PNG" --reference-image-sha256 "$REFERENCE_SHA"
```

The signed manifest binds that exact reference CID; the worker fully decodes
and validates it, copies the verified bytes to a private job directory, and
uses `--ref-image` for inference. The CLI retains the reference in the
private signed run bundle for subsequent `lumend verify`; Desktop uses a
transient state directory and discards it after verification. Reference
editing is refused for other profiles.

### Modern-model execution evidence (2026-12-05)

Local M5 Max Metal, same prompt and seed 42, 1024 × 1024, the existing
INT8-convrot weights from the ComfyUI inventory, and a 24 GiB VRAM budget.

| Profile | Steps | Sampling | End-to-end | Output |
|---|---:|---:|---:|---|
| Qwen-Image-2.1 Turbo | 8 | 65.31 s | 86.500 s | Verified PNG |
| FLUX.3 Klein | 16 | 120.12 s | 133.874 s | Verified PNG |

End-to-end includes hash verification and loading; these are single local
runs and not matched performance comparisons with the separate ComfyUI
baseline. Both receipts bind the denoiser, text encoder and VAE hashes.
The images and receipts are in `target/lumen-lab/state/run-Zy8KPN/` and
`target/lumen-lab/state/run-ZeqD4v/`; the backend logs are in
`target/lumen-lab/evidence/`. Modern-model multi-device execution remains
unqualified.

## Optional Phase RPC lab

The release ZIP tested above lacks the RPC plugin. LUCID's installed b12977
RPC server speaks major version 11; the checked-out diffusion GGML submodule
`5db9ef67837ac4595b7d1470ef8070bf6c69b0f3` speaks 10.0.3. Keep the
runtimes separate. Build the matching upstream fork, with Metal and RPC, on
macOS for the lab:

```bash
git clone --depth 1 --branch master-1195-f036d77 \
  https://github.com/leejet/stable-diffusion.cpp.git /tmp/lumen-sd-src
git -C /tmp/lumen-sd-src submodule update --init --depth 1 ggml
cmake -S /tmp/lumen-sd-src -B /tmp/lumen-sd-src/build \
  -DCMAKE_BUILD_TYPE=Release -DSD_RPC=ON -DSD_METAL=ON \
  -DSD_OPENSSL=OFF -DSD_WEBP=OFF -DSD_WEBM=OFF \
  -DSD_BUILD_SHARED_LIBS=ON -DSD_BUILD_SHARED_GGML_LIB=ON
cmake --build /tmp/lumen-sd-src/build --target sd-cli -j 8
BIN=/tmp/lumen-sd-src/build/bin
clang++ -std=c++17 -O2 -I /tmp/lumen-sd-src/ggml/include \
  crates/lumend/lab/rpc-helper.cpp -L "$BIN" \
  -lggml -lggml-base -lggml-rpc '-Wl,-rpath,@loader_path' \
  -o "$BIN/lumen-rpc-helper"
```

The helper binds IPv4 loopback alone. Use a dedicated lab runtime and
trusted peer; never expose the raw GGML RPC socket to a public network.
The matching RPC runtime can be exercised using the real two-identity
loopback smoke test (macOS/Linux Python 3.11+):

```bash
python3 crates/lumend/lab/smoke.py \
  --lumend "$LUMEND" --runtime "$BIN/sd-cli" --helper "$BIN/lumen-rpc-helper" \
  --model "$MODEL" --model-sha256 "$MODEL_SHA" --state-dir "$STATE"
```

The script launches a helper, an explicitly authorized Phase provider and an
outbound Phase tunnel, probes a device, tests a stranger identity, generates
a real image and checks its receipt. It tears down only the processes it
starts. It runs on one host; this does not qualify distinct physical GPUs.

For a separate trusted machine, build the same GGML revision for its backend
and use the manual CLI commands. Exchange the client's `lumend peer-id
--state-dir <private-state>` result with the provider. The provider runs the
loopback-only native helper and then `lumend rpc-serve --state-dir
<private-state> --allow-peer <client-id> --listen <explicit-phase-multiaddr>
--target 127.0.0.1:<helper-port>`. The client passes the provider's printed
multiaddress to `lumend rpc-forward --state-dir <private-state> --peer
<provider-multiaddr>`; its printed loopback endpoint is provided to
`devices` and `generate` using `--rpc`. Prefer the explicit device names
returned by the probe. A representative placement is
`--backend 'diffusion=RPC0,te=CPU,vae=CPU'`. With multiple compatible
devices, the pinned backend also accepts layer-split placement such as
`diffusion=MTL0&RPC0` for supported transformer models. RPC jobs use
ordinary attention because remote flash-attention capability parity is
unverified.

These lab commands use authenticated Phase RPC transport with a single exact
peer allowlist and bounded tunnel sessions. They are independent of LUCID
production enrollment and resource policy. The operator must coordinate
resources with other work. No automatic model advertisements, public serving,
Tor transport, or remote whole-job scheduling are provided by this prototype.
The receipt authenticates the coordinator's manifest and output bytes; it
does not establish independent correctness or per-device execution evidence.

## Initial physical-host evidence (2026-12-05)

All runs used the same pinned SD 1.5 checkpoint, seed 42, 512 × 512 and
12 steps on the Apple M5 Max. Total time includes model digest verification
and generation.

| Placement | Total | Result |
|---|---:|---|
| Local MTL0 only | 9.820 s | verified PNG |
| Local CPU encoder/VAE, Phase RPC Metal denoiser | 28.999 s | verified PNG |
| Local Metal encoder/VAE, Phase RPC Metal denoiser | 19.175 s | verified PNG |

The last two runs used separate Phase identities and separate backend
processes on one physical M5 Max. Both transferred 2,283,309,617 bytes to
the helper and received 1,576,316 bytes during the generation tunnel. A
third, unauthorized identity could not enumerate the RPC device. A separate
real Ctrl-C run produced a cancelled receipt without publishing an image.

The initial remote flash-attention attempt failed at the helper; retrying
with ordinary attention completed successfully. The locally built RPC
runtime used the pinned upstream commit f036d778c08c8dc7173adda072848cd89f22e47f
and GGML 5db9ef67837ac4595b7d1470ef8070bf6c69b0f3. Distinct physical GPUs
and diffusion-layer splitting still require a controlled cross-host run.
The generated images, model, runtime, and lab evidence are stored in the
ignored `target/lumen-lab/` directory of the prototype worktree.

## Verification

```bash
cargo test --offline -p lumend -p phase-protocol
cargo clippy --offline -p lumend -p phase-protocol --all-targets -- -D warnings
cargo check --offline --workspace --all-targets
```
