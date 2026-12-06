# Milestone: Client API and Preview Stream

**Status:** ⬜ Not started
**Blocking:** Yes
**Depends on:** Product Contract and Local Diffusion Worker
**Tracker:** [README.md](./README.md)

## Outcome

The chosen diffusion-native client drives LUMEN through a faithful, bounded compatibility API. Requests translate into signed Phase jobs; progress and optional previews arrive live; cancellation reaches the worker; and final artifacts are returned/retrieved exactly as the client expects.

This is a product edge, not a protocol layer. Third-party API concepts remain in the LUMEN application just as Ollama translation remains inside LUCID. Generic Phase crates see only signed jobs, job events, and artifact references (`memory-bank/decisions.md:861-875`).

## First-party Desktop integration design

**Design direction (2026-12-05):** LUCID Desktop is the shared user-facing
workspace. Image generation and reference-image editing are native Chat
operations backed by the LUMEN workload engine in `lucidd`; the independent `lumend` CLI remains a research surface. The first Desktop
experience is chat-first; a more elaborate image editor can be considered
after users demonstrate a need for masks, layers, or comparison workflows.
This section records product direction and a build plan, not a completed
Desktop milestone. The existing release gates still apply.

### Prototype implementation status — engine boundary correction

The worktree now routes image operations through `lucidd`, which owns
`image_engine.rs`, the model catalog, signed image worker, policy and
exclusive shared execution slots. The Desktop controller is a thin
authenticated HTTP proxy, never an inference/runtime supervisor.

The distributed Qwen path queries point-to-point signed nonce-bound
capacity offers, packs exact contiguous transformer blocks, and binds
the chosen helpers through a versioned leased Phase RPC service (no
fallback to text RPC v1/v2). Helpers must be enrolled and opt in to image
sharing; each job lease is peer-bound, time-bounded, allows a bounded
number of discovery/compute sockets, and holds shared GPU exclusivity
until the helper process stops. The pinned runtime patch enforces exact
Qwen graph-cut groups and confirms the selected block counts. A signed
placement commitment and receipt bind the verified output to the plan.
The helper runtime independently bounds cumulative managed buffer bytes.
Activity Monitor receives only anonymous block counts, route, phase and
progress.

Local image generation and FLUX.3 single-PNG editing were previously
qualified with real models. The distributed Qwen path has passed physical two-host generation and revocation/recovery in the isolated lab and is merged for development at `7e3547a`. No public-release milestone is complete. FLUX distributed editing, model fragment residency, signed cross-platform runtime packages, Tor mode, durable image history and broader cross-workload resource contention qualification remain open gates.

### Recorded distributed lab evidence (2026-12-05)

The real two-daemon loopback test completed a 256 × 256 Qwen Image 2.1
Turbo image in **306.773 s** using 14 GiB coordinator and 12 GiB helper
budgets. The patched runtime reported exactly **8 + 24 transformer
blocks** on `MTL0` and `RPC0`, with 1,924.4 MiB and 4,996.1 MiB of
assigned denoiser tensors respectively. All eight denoising steps
completed; lucidd verified the signed plan, committed artifact and
PNG SHA-256 before delivering the result. The second run disabled helper
image sharing at step 1/8; the RPC backend stopped, the engine returned
an error (no successful image, no local fallback), and both isolated
daemons shut down normally.

Evidence: ignored
`target/lumen-lab/evidence/engine-slicing-1796487049/distributed.png`
and `result.json`. The PNG SHA-256 begins `bb05cb8cb82ad1d2`.
This is **two real authenticated nodes using one physical M5 Max GPU**,
not a two-physical-host hardware acceptance. The observed latency is
not representative of a qualified multi-host deployment. The physical helper test subsequently passed (below); distributed FLUX remains an open release/feature qualification, not a development merge blocker.

### Recorded physical lab evidence (2026-12-05)

Two distinct physical Macs (M5 Max coordinator and 16 GiB M1 iMac helper) completed Qwen Image Turbo over a direct authenticated Phase connection. SSH was used only for lab setup and loopback control, not compute transport.

| Run | Result | Evidence |
|---|---|---|
| 512×512, diagnostic logging build | 25+7 blocks, 500.335 s | PNG CID starts `c72594281bf6f2ef` |
| 1024×1024, unmodified build | 31+1 blocks, 255.445 s | PNG CID starts `0de2412c2a75a812` |
| Disabled sharing / mid-job revocation / post-revocation refusal | Refused / terminal error without successful image or local fallback / refused | Explicit operator toggle; cleared activity |
| Explicit re-enable, 256×256 | 31+1 blocks, 52.781 s | PNG CID starts `bd6ab45866f59545` |

All successful runs verified image dimensions, SHA-256, placement and receipt before delivery. The M1 iMac returned to baseline memory availability and both isolated daemons exited cleanly; no standing service was installed. Nonzero helper allocation proves physical distributed execution, not correctness of arbitrary untrusted tensor computation. Raw lab logs and images remain private and excluded from version control.

### Architecture and reuse

```text
LUCID Desktop / CLI / API
    |
    +-- lucidd (placement, policy, shared GPU scheduler)
          |-- text inference worker
          |-- LUMEN diffusion worker
          |
          +-- Phase
                  identities, signed jobs, discovery, transport,
                  artifact store, output commitments, receipts
```

LUMEN is a specialized execution backend owned by the LUCID daemon.
The Desktop presents both workflows without managing either runtime. It must remain possible to use LUMEN with the CLI
or a diffusion-native API without running Desktop or loading an LLM.

Reuse Phase's existing `Worker` / `JobHandle` / `JobEvent` interface,
signed manifest and receipt types, content-addressed artifact storage, and
encrypted peer transports. LUMEN owns its image job schema, bundle validation,
backend-specific model loading, placement, queue, and operator policy. In
Desktop reuse the composer, slash-command, tool approval/activity,
attachment and rich-message patterns from
`apps/lucid-desktop/src/lib/ChatPanel.svelte`,
`apps/lucid-desktop/src/lib/chatClient.ts` and
`apps/lucid-desktop/src-tauri/src/tools_hub.rs`. Future product integration
must avoid concurrent libp2p listeners with the same identity, and must
define how Trusted Circle membership and workload-specific grants are
associated with LUMEN's identity.

The CLI research prototype in [crates/lumend](../../../crates/lumend/README.md)
has already generated and verified SD 1.5, Qwen-Image-2.1 Turbo and FLUX.3 Klein
images. It also demonstrated component-level RPC over an authenticated Phase
tunnel on one physical M5 Max. Its pinned diffusion GGML RPC v10.0.3 differs
from the current LUCID RPC v11 runtime. Reuse the generic Phase tunnel while
retaining separate compatible native runtimes. Remote whole-image routing and broader cross-platform/heterogeneous qualification remain open. Exact Qwen transformer splitting and bounded shared GPU admission are implemented; physical Apple Silicon evidence is recorded above.

### Chat composer: direct and conversational generation

- Add `/image` to the existing slash-command picker, and a Create Image
  action in the chat composer. Selecting either switches the composer to
  image mode for that request, with the option to return to ordinary chat.
- Show compact contextual controls for model (Auto or explicit image model),
  aspect ratio/resolution, and execution (Local Only, or Authorized Circle).
  Keep seed and profile-specific overrides in expandable advanced controls.
  Use the selected model's recommended steps, guidance and scheduler by
  default, and show incompatible/unsupported options clearly.
- A direct `/image` submission creates the image job without routing the
  prompt through a language model. The user can use LUMEN on a machine
  with no resident or installed LLM.
- Expose a native `generate_image` tool when LUMEN has an available,
  authorized execution path and the user enables it. A chat model can ask
  for generation using the same typed request and existing approval card.
  Manual submission and tool calling converge on one job execution path.
- An explicit model selection must resolve to that model's exact verified
  bundle; never silently substitute a model on failure. Auto selects an
  eligible image model under the user's route/privacy policy, displays the
  resolved name and records the exact bundle in the signed request.
- Keep the image selector scoped to image mode, so chat model selection
  continues to describe the language model used for the conversation.

Use a minimal tool schema (proposed example, subject to final API contract):

```json
{
  "name": "generate_image",
  "arguments": {
    "prompt": "A futuristic Copenhagen railway station at golden hour",
    "model": "auto",
    "width": 1024,
    "height": 1024,
    "seed": 42
  }
}
```

Omitting seed requests randomness, and the resolved seed is recorded before
execution and shown in the generation details. Route selection and any
remote permission live in the trusted Desktop/daemon policy, outside
untrusted model-generated arguments. Start with one image per job.

### Model import, catalog, and provider consent

- Reuse the established model-management and content-addressed download
  patterns. Provide a workload-filtered image model catalog and an Import
  Model workflow for supported safetensors/GGUF formats. A model bundle is
  an immutable manifest binding denoiser, text encoder, VAE, required
  auxiliary components and a validated generation profile by CID. Pin
  aliases to bundle identity before signing the job. The development
  prototype already verifies separate component hashes; a deployable
  bundle manifest and model catalog still need the artifact-plane work.
- Offer independently selected Local and Trusted Circle model candidates,
  and explicit model provisioning requests for peers willing to accept
  new weights. Retain operator control over sources, model admission,
  permissions, disk quota, transfer limits and supported backend formats.
- Providing inference, helping an inference cluster, providing image
  generation and helping image generation require distinct operator
  grants. Image serving is off by default. Existing Circle enrollment
  establishes identity but does not implicitly authorize a new workload.
  Respect pause, revocation, battery/thermal limits, capabilities and
  local priority. Never fetch or execute a model-supplied path, URL,
  arbitrary graph/plugin, or unapproved weight component.
- Both workers may use the same GPU or unified memory. Before enabling
  simultaneous sharing, coordinate an aggregate per-device memory and
  concurrency budget and resource reservations across LUCID and LUMEN.
  Release reservations on completion, failure and cancellation.

### Async jobs, inline artifacts, and editing

Proposed first-party application contract (final wire details belong in
the API contract below):

1. Submit a typed generation request locally; return an opaque job ID
   promptly after admission. Expose authorized status/events and cancel
   by job ID. States include queued, loading/provisioning, generating
   (current/total steps), finalizing, completed, cancelled and failed.
2. Display a compact activity card in the conversation with the resolved
   model, route, state, actual step progress when available, Stop, and
   optional bounded ephemeral previews. Use metadata only in Activity
   Monitor. Do not invent progress or block on a synchronous tool call.
3. Commit the final image in the Phase artifact store. Verify the signed
   terminal result and exact artifact CID before marking the image
   verified in Desktop. Carry a typed result/artifact reference (opaque
   CID, MIME, size, dimensions, receipt binding) through authenticated
   local IPC/API. The current `ToolExecutionResult` string-only contract
   and the 30-second MCP call timeout are unsuitable for long-running
   image generation. Extend native tool results with a typed artifact
   field and async job lifecycle; preserve existing text-tool behavior.
   The tool result in LLM context contains concise metadata/reference,
   not raw PNG bytes or base64. The trusted UI resolves and renders
   the image using an authorized local artifact reader.
4. Render the completed image inline with Save/Download, Regenerate, Edit,
   and details (model, size, seed, parameters, route, receipt status).
   Regenerate can preserve settings and choose the same or a new seed.
5. Edit opens image mode with the chosen generated/attached image as a
   reference and a new instruction, e.g. “change the lighting to
   nighttime.” For each model with qualified image-to-image support,
   encode the source as a verified input artifact and bind its CID in the
   new signed job. Preserve the original image and produce a new result
   and receipt. A user-uploaded reference follows the same validation.
   Do not send a reference to an LLM merely because it is displayed.
   The first release's text-to-image path is independent of later
   image-to-image support; inpainting/masks and complex edits remain
   feature-gated until qualified.

A user who chooses Local Only must never have prompts, reference images,
or computation sent to a remote helper. For an authorized remote job,
clearly disclose the route and that the serving operator can see the
submitted content. Tor/Tails behavior stays fail-closed until LUMEN
qualifies the existing Tor transport and retention requirements. Generated
images and manifests follow the user's history/retention setting: private
opt-in durable history, transient artifacts for RAM-only mode, and no
unrequested telemetry or public publication. Ensure reference lifetimes
cover active jobs/retained conversations while permitting authorized cleanup;
do not persist raw prompt/image content in operational logs.

### Integration order and acceptance

| Stage | Deliverable | Acceptance |
|---|---|---|
| Desktop integration foundation | Managed independent LUMEN runtime, typed submit/status/cancel and artifact retrieval, direct CLI parity | Local cold start and failure recovery; signed result and exact PNG verification; LUCID chat unaffected |
| Chat-first generation | `/image` composer, image model/route selector, job activity, Stop, inline result/download/regenerate | One qualified modern image generated directly without any LLM; real cancellation frees capacity; invalid/tampered artifacts are refused |
| Tool integration | Native `generate_image` tool, explicit approvals and typed image results | Tool-capable LLM requests the same job; one authorization controls one invocation; long jobs outlive the old MCP timeout and do not push image bytes into context |
| Authorized peers and model choice | Workload-scoped enrollment/serving, image model catalog, verified bundle import and provisioning, shared resource limits | Local Only cannot leave the device; two physical nodes complete and verify a remote whole-image job; unsupported bundles/unauthorized peers refused; no concurrent memory overcommit |
| Reference editing | Image-card Edit, user attachments, signed input reference and separate result | At least one qualified model edits an image and returns a verified new artifact; original image remains available; policy and receipt include reference input |
| Further UX | Optional advanced editor and additional tools when demand warrants | Evidence-driven scope decision; no duplicate generation backend |

Keep UI/component changes on the LUMEN integration branch until review.
Do not mark existing product, API, or release-qualification milestones
complete on the basis of this design or a same-host research demonstration.

## API contract

The product ADR must define:

- Supported endpoint(s), methods, content types, auth, and version compatibility.
- Supported request fields and exact behavior for unsupported fields/nodes.
- Upload versus artifact-reference flows.
- Job submit, queue/status, progress/preview, cancel, final result, history/lookup, and artifact fetch behavior.
- Error mapping and retry semantics.
- Local/remote route disclosure and privacy warning.
- Limits and rate behavior visible to clients.

## Work packages

### Request translation

- [ ] Parse with strict body/field/depth/count/size limits.
- [ ] Validate client identifiers, filenames, paths, graph/node types, parameters, dimensions, steps, batch, and seeds.
- [ ] Reject arbitrary executable/custom plugin nodes unless individually approved and sandboxed.
- [ ] Convert uploads to verified content artifacts before creating the job manifest.
- [ ] Resolve human model aliases to verified bundle CIDs.
- [ ] Construct the approved LUMEN job spec; do not pass opaque unvalidated client graphs straight to a backend.
- [ ] Sign/submit through the same internal path used by remote routing.

### Progress and previews

- [ ] Map worker `ProgressUpdate` to the client’s expected queue/load/step state.
- [ ] Rate-limit/coalesce progress so denoise-step chatter cannot exhaust the API or relay.
- [ ] Encode previews at bounded resolution, quality, frequency, and total bytes.
- [ ] State explicitly whether previews are ephemeral informational frames or committed artifacts.
- [ ] Handle clients that do not consume previews without buffering indefinitely.
- [ ] Preserve ordered sequence and terminal uniqueness.

### Cancellation

- [ ] Map client cancel/disconnect to `JobHandle::cancel()`.
- [ ] Make repeated cancellation idempotent.
- [ ] Distinguish queued, running, finalizing, completed, cancelled, and failed states.
- [ ] Define whether completed final artifacts remain retained after late cancellation.
- [ ] Ensure cancellation cannot target another user/job through identifier guessing.

### Final results

- [ ] Return client-compatible result metadata and final artifact handle/URL.
- [ ] Authorize artifact retrieval according to the chosen local/remote API policy.
- [ ] Verify artifact CID before response and optionally on client fetch.
- [ ] Include receipt/provenance extension data without breaking the client’s schema.
- [ ] Support multiple ordered outputs if in the feature envelope.
- [ ] Never return a staging path or host filesystem location.

### API security

- [ ] Bind to safe defaults and require explicit configuration for remote control access.
- [ ] Define authentication separate from Phase peer identity for HTTP clients.
- [ ] Apply request, upload, concurrency, queue, and IP/client rate limits.
- [ ] Prevent SSRF: no arbitrary backend/provider URL fetch from client fields.
- [ ] Prevent path traversal and command/template injection.
- [ ] Sanitize logs and errors; prompts and input images are not operational telemetry.
- [ ] Define CORS/CSRF behavior if browser clients are supported.

## Client test matrix

- Chosen unmodified client/version canonical flow.
- Direct API/curl fixture for deterministic regression coverage.
- Supported and unsupported feature cases.
- Local and remote worker routes.
- Upload/reference, progress, previews enabled/disabled, cancel, multi-output if supported, and final fetch.
- Client disconnect, reconnect/status lookup if supported, malformed/oversized request, unsupported node, invalid artifact, queue full, policy refusal, worker crash, and artifact fetch failure.
- Slow/no-preview consumer under bounded memory.
- API auth, cross-job cancellation/access, CORS/CSRF where relevant, SSRF/path/injection fuzzing.

## Acceptance criteria

- [ ] The designated unmodified client completes the canonical generation flow.
- [ ] API claims match the supported subset; unsupported features fail clearly.
- [ ] Progress and previews arrive before final completion and stay inside approved bounds.
- [ ] Cancellation reaches the real backend and frees capacity.
- [ ] Final artifact fetch returns bytes matching the receipt-bound CID.
- [ ] Local and remote route behavior is visible and privacy disclosure is accurate.
- [ ] HTTP access controls and resource limits pass abuse testing.
- [ ] No client/backend-specific assumptions leak into `phase-*` crates.

## Explicit non-goals

- Cloning an entire third-party UI/backend platform.
- Supporting arbitrary plugin execution for compatibility.
- Using Ollama merely because its server already exists in LUCID.
- Treating previews as final verified output unless explicitly committed.
- Exposing raw local paths to clients or peers.

## Completion evidence required in the tracker

- Approved API compatibility contract.
- Unmodified-client recording and exact version/configuration.
- Preview/cancellation/backpressure measurements.
- HTTP security QA report.
- Exact commit/PR and task documentation.
