// Unit tests for the capability mesh: tool parsing, artifact validation
// (.glb, SVG sandbox), and the HTTP 428 Public Pool consent flow.
// Run with `npm test`.
import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  AttachmentIntake,
  IMAGE_SEED_MAX,
  IMAGE_TOOL_NAME,
  MAX_ATTACHMENT_NAME_CHARS,
  MAX_CAPABILITY_TEXT_BYTES,
  MAX_CHAT_FILE_BYTES,
  MAX_CHAT_FILE_REF,
  MAX_HELD_CHAT_FILE_BYTES,
  assignChatFileRefs,
  base64DecodedLength,
  capabilityIdForTool,
  capabilityRouteLabel,
  capabilityToolResult,
  capabilityVerificationLabel,
  chatFileAttachmentBlocked,
  chatFileBudgetProblem,
  chatFileMime,
  chatFileProblem,
  chatFileRefProblem,
  chatHasFileAttachments,
  chooseImageBackend,
  collectCapabilityInputs,
  displayProviderName,
  heldChatFileBytes,
  imageCommandAttachmentProblem,
  isChatFileRef,
  isMeshToolName,
  meshToolDefinitions,
  normalizeCapabilityCatalog,
  normalizeInvokeOutcome,
  parseImageToolArgs,
  parseMeshToolCall,
  publicPoolChatBlocked,
  publicSpilloverPrompt,
  regenerateAttachmentProblem,
  restoreChatFiles,
  runCapabilityWithConsent,
  sanitizeAttachmentName,
  storeChatFiles,
  summarizeMeshCapabilities,
  validateChatFile,
  type CapabilityArtifact,
  type CapabilityInputMessage,
  type ChatFileAttachment,
  type CapabilityCatalog,
  type CapabilityEntry,
  type CapabilityInputRef,
  type CapabilityInvokeRequest,
} from "../src/lib/chatClient.ts";
import {
  GLB_PREVIEW_LIMITS,
  SVG_ARTIFACT_CSP,
  SVG_FRAME_ATTRIBUTES,
  artifactKind,
  buildSvgArtifactDoc,
  bytesMatchMime,
  decodeBase64,
  encodeBase64,
  formatLatency,
  glbPreviewGeometry,
  isSvgDocument,
  summarizeGlb,
  validateGlb,
} from "../src/lib/capabilityArtifacts.ts";

const SHA = "ab".repeat(32);
const PNG = new Uint8Array([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4]);

function entry(overrides: Partial<CapabilityEntry> = {}): CapabilityEntry {
  return {
    capability_id: "image.generate",
    model_id: "flux3-klein",
    display_name: "FLUX.3 Klein",
    input_mimes: [],
    output_mime: "image/png",
    max_input_bytes: 25 * 1024 * 1024,
    max_output_bytes: 64 * 1024 * 1024,
    estimated_memory_mib: 9000,
    public_share_eligible: true,
    share_scope: "public_pool",
    route: "local",
    provider_name: "Racksworth",
    source: "bridge",
    ...overrides,
  };
}

function catalog(...capabilities: CapabilityEntry[]): CapabilityCatalog {
  return { capabilities, bridged_providers: [] };
}

function definitionOf(tool: { definition: unknown }) {
  return (tool.definition as { function: { name: string; parameters: Record<string, any> } }).function;
}

const AUDIO_REF: CapabilityInputRef = { ref: "artifact-1", label: "speech result", mime: "audio/wav", base64: "UklGRg==" };
const IMAGE_REF: CapabilityInputRef = { ref: "image-1", label: "image 1 attached by the user", mime: "image/png", base64: "iVBORw==" };

describe("capability tool registration", () => {
  test("only capabilities with a provider become tools, with strict schemas", () => {
    assert.deepEqual(meshToolDefinitions(catalog(), { localOnly: false, inputs: [] }), []);
    const tools = meshToolDefinitions(
      catalog(
        entry({ capability_id: "text.translate", output_mime: "text/plain" }),
        entry({ capability_id: "audio.speak", output_mime: "audio/wav", route: "trusted-circle", source: "peer" }),
        entry({ capability_id: "mesh3d.generate", output_mime: "model/gltf-binary" }),
      ),
      { localOnly: false, inputs: [] },
    );
    assert.deepEqual(tools.map((tool) => tool.name), ["mesh_translate", "mesh_speak", "mesh_generate_3d"]);
    for (const tool of tools) {
      const fn = definitionOf(tool);
      assert.equal(fn.name, tool.name);
      assert.equal(fn.parameters.additionalProperties, false);
      assert.equal(tool.source, "LUCID Mesh");
    }
    assert.deepEqual(definitionOf(tools[0]!).parameters.required, ["text", "target_language"]);
  });

  test("an unrenderable output type never becomes a tool", () => {
    const tools = meshToolDefinitions(
      catalog(entry({ capability_id: "audio.speak", output_mime: "application/octet-stream" })),
      { localOnly: false, inputs: [] },
    );
    assert.deepEqual(tools, []);
  });

  test("Local Only offers only capabilities served on this device", () => {
    const remote = catalog(
      entry({ capability_id: "music.generate", output_mime: "audio/wav", route: "trusted-circle", source: "peer" }),
      entry({ capability_id: "video.generate", output_mime: "video/mp4", route: "public-pool", source: "peer" }),
    );
    assert.deepEqual(meshToolDefinitions(remote, { localOnly: true, inputs: [] }), []);
    // Outside Local Only a Public Pool-only capability is offered: it always asks first.
    assert.deepEqual(
      meshToolDefinitions(remote, { localOnly: false, inputs: [] }).map((tool) => tool.name),
      ["mesh_generate_music", "mesh_generate_video"],
    );
  });

  test("input tools appear only with compatible inputs and list exactly those", () => {
    const transcribe = catalog(
      entry({ capability_id: "audio.transcribe", output_mime: "text/plain", input_mimes: ["audio/wav"] }),
      entry({ capability_id: "document.ocr", output_mime: "text/markdown", input_mimes: ["image/png", "application/pdf"] }),
    );
    assert.deepEqual(meshToolDefinitions(transcribe, { localOnly: false, inputs: [] }), []);
    const tools = meshToolDefinitions(transcribe, { localOnly: false, inputs: [AUDIO_REF, IMAGE_REF] });
    assert.deepEqual(tools.map((tool) => tool.name), ["mesh_transcribe", "mesh_ocr"]);
    assert.deepEqual(definitionOf(tools[0]!).parameters.properties.input.enum, ["artifact-1"]);
    assert.deepEqual(definitionOf(tools[1]!).parameters.properties.input.enum, ["image-1"]);
    assert.deepEqual(definitionOf(tools[1]!).parameters.required, ["input"]);
    // A provider that does not accept the type gets no input from it.
    const jpegOnly = catalog(entry({ capability_id: "document.ocr", output_mime: "text/plain", input_mimes: ["image/jpeg"] }));
    assert.deepEqual(meshToolDefinitions(jpegOnly, { localOnly: false, inputs: [IMAGE_REF] }), []);
  });

  test("renderable types lucidd can't route are never advertised as tools", () => {
    // SVG keeps its sandboxed renderer, but no daemon can produce it today.
    const tools = meshToolDefinitions(
      catalog(
        entry({ capability_id: "image.generate", output_mime: "image/svg+xml" }),
        entry({ capability_id: "audio.speak", output_mime: "audio/mpeg" }),
        entry({ capability_id: "music.generate", output_mime: "audio/ogg" }),
      ),
      { localOnly: false, inputs: [] },
    );
    assert.deepEqual(tools, []);
    assert.equal(chooseImageBackend(catalog(entry({ output_mime: "image/svg+xml" })), { lumenReady: false, localOnly: false }), null);
  });

  test("an input is offered only within the provider's size limit and a routable type", () => {
    const ocr = (maxInputBytes: number) =>
      catalog(entry({ capability_id: "document.ocr", output_mime: "text/markdown", input_mimes: ["image/png"], max_input_bytes: maxInputBytes }));
    // IMAGE_REF decodes to 4 bytes.
    assert.equal(base64DecodedLength(IMAGE_REF.base64), 4);
    assert.deepEqual(meshToolDefinitions(ocr(3), { localOnly: false, inputs: [IMAGE_REF] }), []);
    assert.equal(meshToolDefinitions(ocr(4), { localOnly: false, inputs: [IMAGE_REF] }).length, 1);
    // The model can't name an oversized input either.
    assert.throws(
      () => parseMeshToolCall("mesh_ocr", { input: "image-1" }, [IMAGE_REF], { catalog: ocr(3), localOnly: false }),
      /needs an input/,
    );
    assert.equal(
      parseMeshToolCall("mesh_ocr", { input: "image-1" }, [IMAGE_REF], { catalog: ocr(4), localOnly: false }).input,
      IMAGE_REF,
    );
    // WebP and MP3 render here, but lucidd can't route them as inputs.
    const webp: CapabilityInputRef = { ref: "image-2", label: "image 2", mime: "image/webp", base64: "UklGRg==" };
    const mp3: CapabilityInputRef = { ref: "artifact-2", label: "song", mime: "audio/mpeg", base64: "SUQz" };
    const permissive = catalog(
      entry({ capability_id: "document.ocr", output_mime: "text/plain", input_mimes: ["image/webp"] }),
      entry({ capability_id: "audio.transcribe", output_mime: "text/plain", input_mimes: ["audio/mpeg"] }),
    );
    assert.deepEqual(meshToolDefinitions(permissive, { localOnly: false, inputs: [webp, mp3] }), []);
    assert.throws(() => parseMeshToolCall("mesh_ocr", { input: "image-2" }, [webp]), /needs an input/);
    assert.throws(() => parseMeshToolCall("mesh_transcribe", { input: "artifact-2" }, [mp3]), /needs an input/);
  });

  test("tool names map to capabilities, including the existing image tool", () => {
    assert.equal(capabilityIdForTool(IMAGE_TOOL_NAME), "image.generate");
    assert.equal(capabilityIdForTool("mesh_speak"), "audio.speak");
    assert.equal(capabilityIdForTool("mesh_generate_3d"), "mesh3d.generate");
    assert.equal(capabilityIdForTool("web_search"), null);
    assert.equal(isMeshToolName("mesh_ocr"), true);
    assert.equal(isMeshToolName(IMAGE_TOOL_NAME), false);
  });
});

describe("capability tool call parsing", () => {
  test("valid arguments map to the capability's params", () => {
    assert.deepEqual(
      parseMeshToolCall("mesh_translate", { text: " hola ", target_language: "English" }, []),
      { capability_id: "text.translate", params: { text: "hola", dst: "English" }, input: null },
    );
    assert.deepEqual(
      parseMeshToolCall("mesh_generate_video", { prompt: "waves", duration_seconds: 4 }, []).params,
      { prompt: "waves", duration: 4 },
    );
    const ocr = parseMeshToolCall("mesh_ocr", { input: "image-1" }, [IMAGE_REF]);
    assert.equal(ocr.capability_id, "document.ocr");
    assert.equal(ocr.input, IMAGE_REF);
  });

  test("anything outside the schema is refused with a readable reason", () => {
    const refuse = (name: string, args: unknown, pattern: RegExp, inputs: CapabilityInputRef[] = []) =>
      assert.throws(() => parseMeshToolCall(name, args, inputs), pattern);
    refuse("mesh_translate", { text: "hi" }, /requires target_language/);
    refuse("mesh_translate", { text: "hi", target_language: "en", url: "https://x" }, /does not accept: url/);
    refuse("mesh_translate", ["hi"], /must be an object/);
    refuse("mesh_translate", { text: "   ", target_language: "en" }, /text/);
    refuse("mesh_speak", { text: "x".repeat(4001) }, /at most 4000/);
    refuse("mesh_speak", { text: 42 }, /text/);
    refuse("mesh_generate_video", { prompt: "p", duration_seconds: 11 }, /from 1 to 10/);
    refuse("mesh_generate_video", { prompt: "p", duration_seconds: 2.5 }, /whole number/);
    refuse("mesh_ocr", {}, /needs an input/, [IMAGE_REF]);
    refuse("mesh_ocr", { input: "image-9" }, /needs an input/, [IMAGE_REF]);
    // An input of the wrong type is never sent, even if the model names it.
    refuse("mesh_ocr", { input: "artifact-1" }, /needs an input/, [AUDIO_REF]);
    refuse("generate_image", { prompt: "p" }, /Unknown capability tool/);
  });

  test("3D parts go in the prompt: providers accept no parts_spec", () => {
    const [tool] = meshToolDefinitions(catalog(entry({ capability_id: "mesh3d.generate", output_mime: "model/gltf-binary" })), {
      localOnly: false,
      inputs: [],
    });
    assert.deepEqual(Object.keys(definitionOf(tool!).parameters.properties), ["prompt"]);
    assert.deepEqual(parseMeshToolCall("mesh_generate_3d", { prompt: "a chair: four legs, a seat, a back" }, []).params, {
      prompt: "a chair: four legs, a seat, a back",
    });
    assert.throws(() => parseMeshToolCall("mesh_generate_3d", { prompt: "chair", parts_spec: "legs" }, []), /does not accept: parts_spec/);
  });

  test("language and voice names follow lucidd's remote identifier rule", () => {
    const tools = meshToolDefinitions(
      catalog(
        entry({ capability_id: "text.translate", output_mime: "text/plain" }),
        entry({ capability_id: "audio.speak", output_mime: "audio/wav" }),
        entry({ capability_id: "audio.transcribe", output_mime: "text/plain", input_mimes: ["audio/wav"] }),
      ),
      { localOnly: false, inputs: [AUDIO_REF] },
    );
    const pattern = (tool: string, key: string) =>
      definitionOf(tools.find((t) => t.name === tool)!).parameters.properties[key].pattern as string;
    for (const [tool, key] of [
      ["mesh_translate", "target_language"],
      ["mesh_translate", "source_language"],
      ["mesh_speak", "voice"],
      ["mesh_transcribe", "language"],
    ] as const) {
      const regex = new RegExp(pattern(tool, key));
      for (const ok of ["en", "pt-BR", "zh_Hans", "en_US-lessac"]) assert.ok(regex.test(ok), `${key} ${ok}`);
      for (const bad of ["Brazilian Portuguese", ".", "..", "en:US", "", "é"]) assert.ok(!regex.test(bad), `${key} ${bad}`);
    }
    assert.deepEqual(parseMeshToolCall("mesh_translate", { text: "hola", target_language: "pt-BR", source_language: "es" }, []).params, {
      text: "hola",
      src: "es",
      dst: "pt-BR",
    });
    for (const bad of ["Brazilian Portuguese", "..", "en:US"]) {
      assert.throws(() => parseMeshToolCall("mesh_translate", { text: "hola", target_language: bad }, []), /short code/);
    }
    assert.throws(() => parseMeshToolCall("mesh_speak", { text: "hi", voice: "Lessac (US)" }, []), /short code/);
    assert.throws(() => parseMeshToolCall("mesh_transcribe", { language: "en us", input: "artifact-1" }, [AUDIO_REF]), /short code/);
  });

  test("free text stays within lucidd's 16 KiB UTF-8 limit, without NUL", () => {
    assert.equal(MAX_CAPABILITY_TEXT_BYTES, 16 * 1024);
    // 16,000 characters fit as ASCII, but not as two-byte characters.
    assert.equal(parseMeshToolCall("mesh_translate", { text: "a".repeat(16_000), target_language: "en" }, []).params.text, "a".repeat(16_000));
    assert.throws(() => parseMeshToolCall("mesh_translate", { text: "é".repeat(16_000), target_language: "en" }, []), /text/);
    assert.throws(() => parseMeshToolCall("mesh_translate", { text: "a\u0000b", target_language: "en" }, []), /text/);
  });
});

describe("generate_image arguments", () => {
  test("match LUMEN: paired 64-multiple sizes, a 32-bit seed, a 4096-byte prompt", () => {
    assert.deepEqual(parseImageToolArgs({ prompt: "a lighthouse" }), { prompt: "a lighthouse" });
    assert.deepEqual(parseImageToolArgs({ prompt: "p", width: 512, height: 768, seed: IMAGE_SEED_MAX }), {
      prompt: "p",
      width: 512,
      height: 768,
      seed: 4_294_967_295,
    });
    assert.deepEqual(parseImageToolArgs({ prompt: "p", width: null, height: null, seed: 0 }), { prompt: "p", seed: 0 });
    const refuse = (args: unknown, pattern: RegExp) => assert.throws(() => parseImageToolArgs(args), pattern);
    refuse({ prompt: "p", width: 512 }, /together/);
    refuse({ prompt: "p", height: 512 }, /together/);
    refuse({ prompt: "p", width: 500, height: 512 }, /multiples of 64/);
    refuse({ prompt: "p", width: 2048, height: 512 }, /multiples of 64/);
    refuse({ prompt: "p", width: 0, height: 0 }, /multiples of 64/);
    refuse({ prompt: "p", seed: IMAGE_SEED_MAX + 1 }, /seed/);
    refuse({ prompt: "p", seed: -1 }, /seed/);
    refuse({ prompt: "p", seed: 1.5 }, /seed/);
    refuse({ prompt: "p", steps: 20 }, /takes a prompt/);
    refuse({ prompt: "" }, /prompt/);
    refuse({ prompt: "x".repeat(4097) }, /4096 bytes/);
    refuse({ prompt: "é".repeat(2049) }, /4096 bytes/);
    refuse({ prompt: "a\u0000b" }, /prompt/);
    refuse(["p"], /takes a prompt/);
  });
});

describe("image tool backend", () => {
  const privateImage = catalog(entry({ route: "trusted-circle", source: "peer" }));
  const publicImage = catalog(entry({ route: "public-pool", source: "peer" }));

  test("prefers the mesh when this device or the Trusted Circle offers image.generate", () => {
    assert.equal(chooseImageBackend(privateImage, { lumenReady: true, localOnly: false }), "mesh");
    assert.equal(chooseImageBackend(catalog(entry()), { lumenReady: false, localOnly: true }), "mesh");
  });

  test("keeps local LUMEN when the mesh adds nothing private", () => {
    assert.equal(chooseImageBackend(catalog(), { lumenReady: true, localOnly: false }), "lumen");
    assert.equal(chooseImageBackend(publicImage, { lumenReady: true, localOnly: false }), "lumen");
    assert.equal(chooseImageBackend(privateImage, { lumenReady: true, localOnly: true }), "lumen");
  });

  test("falls back to a consent-gated Public Pool provider, never in Local Only", () => {
    assert.equal(chooseImageBackend(publicImage, { lumenReady: false, localOnly: false }), "mesh");
    assert.equal(chooseImageBackend(publicImage, { lumenReady: false, localOnly: true }), null);
    assert.equal(chooseImageBackend(catalog(), { lumenReady: false, localOnly: false }), null);
  });
});

describe("capability catalog normalization", () => {
  test("drops entries with unknown routes, spoofing text or unlicensed public sharing", () => {
    const raw = {
      capabilities: [
        entry(),
        entry({ route: "Local" as never }),
        entry({ source: "plugin" as never }),
        entry({ capability_id: "Image.Generate" }),
        entry({ provider_name: "Racks‮worth" }),
        entry({ provider_name: "" }),
        entry({ route: "public-pool", source: "peer", public_share_eligible: false }),
        entry({ route: "local", source: "peer" }),
        "junk",
      ],
      bridged_providers: [
        { provider_id: "racksworth", provider_name: "Racksworth", capability_count: 6, last_heartbeat_ms: 1 },
        { provider_id: "x", provider_name: "X", capability_count: -1, last_heartbeat_ms: 1 },
      ],
    };
    const normalized = normalizeCapabilityCatalog(raw);
    assert.equal(normalized.capabilities.length, 1);
    assert.deepEqual(normalized.bridged_providers.map((p) => p.provider_name), ["Racksworth"]);
    assert.deepEqual(normalizeCapabilityCatalog(null), { capabilities: [], bridged_providers: [] });
  });

  test("keeps declared limits and scope, and drops entries that contradict them", () => {
    const kept = normalizeCapabilityCatalog({
      capabilities: [
        entry({ capability_id: "document.ocr", output_mime: "text/markdown", input_mimes: ["image/webp", "image/png"], max_input_bytes: 1024, max_output_bytes: 2048, share_scope: "trusted_circle" }),
      ],
    }).capabilities;
    assert.equal(kept.length, 1);
    assert.equal(kept[0]!.max_input_bytes, 1024);
    assert.equal(kept[0]!.max_output_bytes, 2048);
    assert.equal(kept[0]!.share_scope, "trusted_circle");
    // A type lucidd can't route is skipped; the entry stays usable.
    assert.deepEqual(kept[0]!.input_mimes, ["image/png"]);

    const dropped = [
      entry({ share_scope: "public" as never }),
      entry({ share_scope: undefined as never }),
      entry({ max_input_bytes: 25 * 1024 * 1024 + 1 }),
      entry({ max_input_bytes: -1 }),
      entry({ max_output_bytes: 0 }),
      entry({ max_output_bytes: 64 * 1024 * 1024 + 1 }),
      entry({ output_mime: "image/svg+xml" }),
      entry({ output_mime: "text/csv" }),
      entry({ input_mimes: Array.from({ length: 9 }, () => "image/png") }),
      // The route may not go further than the declared scope.
      entry({ route: "trusted-circle", source: "peer", share_scope: "local_only" }),
      entry({ route: "public-pool", source: "peer", share_scope: "trusted_circle" }),
      entry({ share_scope: "public_pool", public_share_eligible: false }),
    ];
    for (const item of dropped) {
      assert.deepEqual(normalizeCapabilityCatalog({ capabilities: [item] }).capabilities, [], JSON.stringify(item));
    }
  });
});

function okOutcome(artifact: Partial<CapabilityArtifact> = {}) {
  return {
    status: "ok",
    artifact: {
      capability_id: "audio.speak",
      model_id: "piper-ljspeech",
      output_mime: "audio/wav",
      output_base64: "UklGRgAAAABXQVZF",
      artifact_sha256: SHA,
      byte_len: 12,
      route: "local",
      verification: "local",
      provider_name: "Racksworth",
      latency_ms: 840,
      ...artifact,
    },
  };
}

const APPROVAL_REQUIRED = {
  status: "public_approval_required",
  capability_id: "audio.speak",
  provider_count: 3,
  public_fallback_available: true,
};

describe("HTTP 428 Public Pool consent flow", () => {
  const request: CapabilityInvokeRequest = { capability_id: "audio.speak", params: { text: "hello" } };

  test("the first request always forbids public fallback", async () => {
    const sent: CapabilityInvokeRequest[] = [];
    const result = await runCapabilityWithConsent(
      { ...request, allow_public_pool: true },
      async () => assert.fail("must not ask when a private provider answered"),
      async (req) => {
        sent.push(req);
        return okOutcome();
      },
    );
    assert.equal(result.status, "ok");
    assert.equal(sent.length, 1);
    assert.equal(sent[0]!.allow_public_pool, false);
  });

  test("Deny sends nothing to the Public Pool", async () => {
    const sent: CapabilityInvokeRequest[] = [];
    const asked: unknown[] = [];
    const result = await runCapabilityWithConsent(
      request,
      async (offer) => {
        asked.push(offer);
        return false;
      },
      async (req) => {
        sent.push(req);
        return APPROVAL_REQUIRED;
      },
    );
    assert.deepEqual(result, { status: "declined", capability_id: "audio.speak", provider_count: 3 });
    assert.deepEqual(asked, [{ capability_id: "audio.speak", provider_count: 3 }]);
    assert.equal(sent.length, 1);
  });

  test("Allow Once retries exactly once with allow_public_pool and accepts the pool result", async () => {
    const sent: CapabilityInvokeRequest[] = [];
    const result = await runCapabilityWithConsent(
      request,
      async () => true,
      async (req) => {
        sent.push(req);
        return sent.length === 1
          ? APPROVAL_REQUIRED
          : okOutcome({ route: "public-pool", verification: "canary-qualified", provider_name: "volunteer-7f3a" });
      },
    );
    assert.equal(sent.length, 2);
    assert.equal(sent[0]!.allow_public_pool, false);
    assert.equal(sent[1]!.allow_public_pool, true);
    assert.equal(sent[1]!.local_only, false);
    assert.equal(result.status, "ok");
    if (result.status === "ok") {
      assert.equal(result.artifact.route, "public-pool");
      assert.equal(capabilityRouteLabel(result.artifact.route), "Public Pool · Pseudonymous");
      assert.equal(capabilityVerificationLabel(result.artifact.verification), "Canary Qualified");
    }
  });

  test("an approved retry that is refused again fails instead of looping", async () => {
    let calls = 0;
    await assert.rejects(
      runCapabilityWithConsent(request, async () => true, async () => {
        calls += 1;
        return APPROVAL_REQUIRED;
      }),
      /No provider could run this capability/,
    );
    assert.equal(calls, 2);
  });

  test("Local Only never offers the Public Pool", async () => {
    await assert.rejects(
      runCapabilityWithConsent(
        { ...request, local_only: true },
        async () => assert.fail("must not ask in Local Only"),
        async () => APPROVAL_REQUIRED,
      ),
      /No provider could run this capability/,
    );
  });

  test("a private request never accepts a Public Pool or unearned result", async () => {
    for (const [artifact, pattern] of [
      [{ route: "public-pool", verification: "canary-qualified" }, /refused a Public Pool/],
      [{ route: "trusted-circle", verification: "local" }, /unearned verification/],
      [{ route: "local", verification: "receipt-verified" }, /unearned verification/],
      [{ route: "trusted-circle-sharded", verification: "receipt-verified" }, /unknown route/],
    ] as const) {
      await assert.rejects(
        runCapabilityWithConsent(request, async () => true, async () => okOutcome(artifact)),
        pattern,
      );
    }
    await assert.rejects(
      runCapabilityWithConsent({ ...request, local_only: true }, async () => true, async () =>
        okOutcome({ route: "trusted-circle", verification: "receipt-verified" }),
      ),
      /Local Only/,
    );
  });

  test("results are bound to the request and carry exactly one valid payload", () => {
    const bad: Array<Partial<CapabilityArtifact> & Record<string, unknown>> = [
      { capability_id: "music.generate" },
      { artifact_sha256: "AB".repeat(32) },
      { output_mime: "text/html" },
      { output_base64: "not base64!" },
      { output_text: "also text" },
      { latency_ms: -1 },
      { provider_name: "x".repeat(81) },
      // Renderable here, but not a type lucidd can route: refused as a result.
      { output_mime: "image/svg+xml", output_base64: "PHN2Zy8+" },
      { output_mime: "audio/mpeg", output_base64: "SUQz" },
      { output_mime: "text/csv", output_base64: undefined, output_text: "a,b" },
    ];
    for (const patch of bad) {
      assert.throws(() => normalizeInvokeOutcome(okOutcome(patch), request), undefined, JSON.stringify(patch));
    }
    const text = normalizeInvokeOutcome(
      okOutcome({ output_mime: "text/plain", output_base64: undefined, output_text: "hi" }),
      request,
    );
    assert.equal(text.status === "ok" && text.artifact.output_text, "hi");
    assert.throws(() => normalizeInvokeOutcome({ ...APPROVAL_REQUIRED, capability_id: "video.generate" }, request));
    assert.throws(() => normalizeInvokeOutcome({ ...APPROVAL_REQUIRED, public_fallback_available: false }, request));
  });

  test("the approval card copy names the capability and the pseudonymous pool", () => {
    assert.equal(
      publicSpilloverPrompt("audio.speak"),
      "No local speech provider found — run on Public Pool (Pseudonymous)?",
    );
    assert.equal(
      publicSpilloverPrompt("mesh3d.generate"),
      "No local 3D model provider found — run on Public Pool (Pseudonymous)?",
    );
  });
});

describe("tool results returned to the model", () => {
  test("binary artifacts are described, never sent back as bytes", () => {
    const outcome = normalizeInvokeOutcome(okOutcome(), { capability_id: "audio.speak", params: {} });
    assert.equal(outcome.status, "ok");
    if (outcome.status !== "ok") return;
    const result = JSON.parse(capabilityToolResult(outcome.artifact, "artifact-2"));
    assert.equal(result.artifact, "artifact-2");
    assert.equal(result.sha256, SHA);
    assert.equal(result.route, "Local");
    assert.ok(!JSON.stringify(result).includes("UklGRgAAAABXQVZF"));
  });

  test("text artifacts are returned, bounded", () => {
    const long = "a".repeat(20_000);
    const outcome = normalizeInvokeOutcome(
      okOutcome({ output_mime: "text/plain", output_base64: undefined, output_text: long }),
      { capability_id: "audio.speak", params: {} },
    );
    if (outcome.status !== "ok") return assert.fail();
    const result = JSON.parse(capabilityToolResult(outcome.artifact, null));
    assert.equal(result.truncated, true);
    assert.ok(result.text.length <= 12_001);
  });
});

// ---------------------------------------------------------------------------

function glb(json: object, bin?: Uint8Array): Uint8Array {
  const encoded = new TextEncoder().encode(JSON.stringify(json));
  const jsonLength = Math.ceil(encoded.length / 4) * 4;
  const binLength = bin ? Math.ceil(bin.length / 4) * 4 : 0;
  const total = 20 + jsonLength + (bin ? 8 + binLength : 0);
  const out = new Uint8Array(total);
  const view = new DataView(out.buffer);
  view.setUint32(0, 0x46546c67, true);
  view.setUint32(4, 2, true);
  view.setUint32(8, total, true);
  view.setUint32(12, jsonLength, true);
  view.setUint32(16, 0x4e4f534a, true);
  out.fill(0x20, 20, 20 + jsonLength);
  out.set(encoded, 20);
  if (bin) {
    view.setUint32(20 + jsonLength, binLength, true);
    view.setUint32(24 + jsonLength, 0x004e4942, true);
    out.set(bin, 28 + jsonLength);
  }
  return out;
}

function triangleGlb(extra: Record<string, unknown> = {}, indices = [0, 1, 2]) {
  const bin = new Uint8Array(44);
  const view = new DataView(bin.buffer);
  [0, 0, 0, 1, 0, 0, 0, 1, 0].forEach((value, i) => view.setFloat32(i * 4, value, true));
  indices.forEach((value, i) => view.setUint16(36 + i * 2, value, true));
  const json = {
    asset: { version: "2.0", generator: "Inkling-2-Mini" },
    scene: 0,
    scenes: [{ nodes: [0] }],
    nodes: [{ mesh: 0, translation: [10, 0, 0] }],
    meshes: [{ primitives: [{ attributes: { POSITION: 0 }, indices: 1 }] }],
    buffers: [{ byteLength: 44 }],
    bufferViews: [
      { buffer: 0, byteOffset: 0, byteLength: 36 },
      { buffer: 0, byteOffset: 36, byteLength: 6 },
    ],
    accessors: [
      { bufferView: 0, componentType: 5126, count: 3, type: "VEC3", min: [0, 0, 0], max: [1, 1, 0] },
      { bufferView: 1, componentType: 5123, count: 3, type: "SCALAR" },
    ],
    ...extra,
  };
  return glb(json, bin);
}

describe(".glb header validation", () => {
  test("accepts a glTF 2.0 binary and reads its JSON and BIN chunks", () => {
    const bytes = triangleGlb();
    const header = validateGlb(bytes);
    assert.equal(header.ok, true);
    assert.equal(header.version, 2);
    assert.equal(header.bin?.length, 44);
    assert.equal(bytesMatchMime("model/gltf-binary", bytes), true);
    // The magic is exactly "glTF" (0x67 0x6C 0x54 0x46).
    assert.deepEqual(Array.from(bytes.subarray(0, 4)), [0x67, 0x6c, 0x54, 0x46]);
  });

  test("rejects wrong magic, version, length and chunks", () => {
    const valid = triangleGlb();
    const mutate = (at: number, value: number) => {
      const copy = valid.slice();
      new DataView(copy.buffer).setUint32(at, value, true);
      return copy;
    };
    assert.match(validateGlb(mutate(0, 0x46546c66)).error!, /Missing glTF header/);
    assert.match(validateGlb(mutate(4, 1)).error!, /version 1/);
    assert.match(validateGlb(mutate(8, valid.length + 4)).error!, /length/);
    assert.match(validateGlb(mutate(16, 0x004e4942)).error!, /not JSON/);
    assert.match(validateGlb(mutate(12, valid.length)).error!, /Invalid JSON chunk/);
    assert.match(validateGlb(new Uint8Array([0x67, 0x6c, 0x54, 0x46])).error!, /Too short/);
    assert.match(validateGlb(glb([1, 2] as unknown as object)).error!, /Invalid glTF JSON/);
    const garbled = valid.slice();
    garbled[21] = 0xff;
    assert.match(validateGlb(garbled).error!, /Unreadable JSON/);
    assert.equal(bytesMatchMime("model/gltf-binary", valid.subarray(0, valid.length - 4)), false);
  });

  test("summarizes geometry and flags external references", () => {
    const header = validateGlb(
      triangleGlb({ images: [{ uri: "https://tracker.example/t.png" }, { uri: "data:image/png;base64,AAAA" }] }),
    );
    const summary = summarizeGlb(header.json!);
    assert.equal(summary.meshes, 1);
    assert.equal(summary.vertices, 3);
    assert.equal(summary.triangles, 1);
    assert.deepEqual(summary.size, [1, 1, 0]);
    assert.equal(summary.generator, "Inkling-2-Mini");
    assert.equal(summary.externalUris, 1);
  });

  test("the zero-network preview applies node transforms and reads only the BIN chunk", () => {
    const geometry = glbPreviewGeometry(validateGlb(triangleGlb()))!;
    assert.deepEqual(Array.from(geometry.positions), [10, 0, 0, 11, 0, 0, 10, 1, 0]);
    assert.deepEqual(Array.from(geometry.edges), [0, 1, 1, 2, 2, 0]);
    assert.deepEqual(geometry.center, [10.5, 0.5, 0]);
    // Compressed, external or malformed geometry is never previewed.
    assert.equal(glbPreviewGeometry(validateGlb(triangleGlb({ extensionsRequired: ["KHR_draco_mesh_compression"] }))), null);
    assert.equal(glbPreviewGeometry(validateGlb(triangleGlb({ buffers: [{ byteLength: 44, uri: "https://x/b.bin" }] }))), null);
    assert.equal(glbPreviewGeometry(validateGlb(triangleGlb({}, [0, 1, 7]))), null);
    assert.equal(glbPreviewGeometry({ ok: false }), null);
  });

  test("the preview shares one vertex budget across every draw and primitive", () => {
    // Many primitives reusing one accessor must not each allocate a copy.
    const repeated = (copies: number) => {
      const header = validateGlb(triangleGlb());
      const json = header.json as { meshes: Array<{ primitives: unknown[] }> };
      json.meshes[0]!.primitives = Array.from({ length: copies }, () => ({ attributes: { POSITION: 0 }, indices: 1 }));
      return header;
    };
    assert.notEqual(glbPreviewGeometry(repeated(5), 45_000, 15), null);
    assert.equal(glbPreviewGeometry(repeated(6), 45_000, 15), null);
    const start = performance.now();
    assert.equal(glbPreviewGeometry(repeated(1_000_000), 45_000, 30), null);
    assert.ok(performance.now() - start < 1_000);
  });

  test("thousands of invalid or unsupported primitives exit fast on the work budget", () => {
    const header = validateGlb(triangleGlb());
    const json = header.json as Record<string, any>;
    // A large accessor table made every per-primitive lookup expensive. No
    // primitive here is valid, so none ever touches the vertex budget.
    json.accessors = [...json.accessors, ...Array.from({ length: 200_000 }, () => ({ type: "MAT4" }))];
    json.meshes = [
      {
        primitives: Array.from({ length: 20_000 }, (_, i) =>
          i % 4 === 0
            ? { attributes: { POSITION: 999_999 } }
            : i % 4 === 1
              ? { mode: 1, attributes: { POSITION: 0 } }
              : i % 4 === 2
                ? { attributes: { POSITION: 2 } }
                : "junk",
        ),
      },
    ];
    json.nodes = Array.from({ length: 4_000 }, () => ({ mesh: 0 }));
    json.scenes = [{ nodes: json.nodes.map((_: unknown, i: number) => i) }];
    const start = performance.now();
    assert.equal(glbPreviewGeometry(header), null);
    assert.ok(performance.now() - start < 500, `took ${performance.now() - start} ms`);
  });

  test("node, primitive and accessor work have independent budgets", () => {
    // 200 invalid primitives, then the one real triangle.
    const header = validateGlb(triangleGlb());
    const json = header.json as Record<string, any>;
    json.meshes[0].primitives = [
      ...Array.from({ length: 200 }, () => ({ attributes: { POSITION: 99 } })),
      { attributes: { POSITION: 0 }, indices: 1 },
    ];
    assert.notEqual(glbPreviewGeometry(header), null);
    assert.equal(glbPreviewGeometry(header, 45_000, 2_000_000, { primitives: 200 }), null);
    assert.equal(glbPreviewGeometry(header, 45_000, 2_000_000, { accessors: 200 }), null);
    assert.notEqual(glbPreviewGeometry(header, 45_000, 2_000_000, { primitives: 201, accessors: 202 }), null);
    // More nodes than the budget: no preview, without walking them.
    json.nodes = Array.from({ length: GLB_PREVIEW_LIMITS.nodes + 1 }, () => ({ mesh: 0 }));
    json.scenes = [{ nodes: [0] }];
    assert.equal(glbPreviewGeometry(header), null);
  });

  test("a deep node chain is walked without recursion, and cycles end", () => {
    const header = validateGlb(triangleGlb());
    const json = header.json as Record<string, any>;
    const depth = 50_000;
    json.nodes = Array.from({ length: depth }, (_, i) =>
      i < depth - 1 ? { children: [i + 1], translation: [1, 0, 0] } : { mesh: 0 },
    );
    json.scenes = [{ nodes: [0] }];
    const geometry = glbPreviewGeometry(header, 45_000, 2_000_000, { nodes: depth })!;
    assert.notEqual(geometry, null);
    // Every ancestor's transform applies.
    assert.equal(geometry.positions[0], depth - 1);
    json.nodes = [{ children: [1] }, { children: [0], mesh: 0 }];
    json.scenes = [{ nodes: [0] }];
    assert.notEqual(glbPreviewGeometry(header), null);
  });

  test("a non-object table entry never shifts later indices", () => {
    const header = validateGlb(triangleGlb());
    const json = header.json as Record<string, any>;
    json.accessors = [null, ...json.accessors];
    json.bufferViews = ["junk", ...json.bufferViews];
    json.accessors[1].bufferView = 1;
    json.accessors[2].bufferView = 2;
    json.meshes = [null, { primitives: [{ attributes: { POSITION: 1 }, indices: 2 }] }];
    json.nodes = [7, { mesh: 1, translation: [10, 0, 0] }];
    json.scenes = [{ nodes: [1] }];
    const geometry = glbPreviewGeometry(header)!;
    assert.deepEqual(Array.from(geometry.positions), [10, 0, 0, 11, 0, 0, 10, 1, 0]);
    // The summary reads the same accessors.
    assert.equal(summarizeGlb(json).vertices, 3);
  });
});

describe("SVG sandbox rules", () => {
  const svg = '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><script>alert(1)</script><image href="https://tracker.example/x.png"/></svg>';
  const svgBase64 = encodeBase64(new TextEncoder().encode(svg));

  test("the frame grants nothing and its policy forbids scripts and network", () => {
    assert.equal(SVG_FRAME_ATTRIBUTES.sandbox, "");
    assert.equal(SVG_FRAME_ATTRIBUTES.referrerpolicy, "no-referrer");
    assert.equal(SVG_FRAME_ATTRIBUTES.csp, SVG_ARTIFACT_CSP);
    const directives = SVG_ARTIFACT_CSP.split(";").map((part) => part.trim());
    for (const required of ["default-src 'none'", "script-src 'none'", "connect-src 'none'", "img-src data:", "frame-src 'none'", "base-uri 'none'", "form-action 'none'"]) {
      assert.ok(directives.includes(required), required);
    }
    assert.ok(!/https?:|\*|'unsafe-eval'|allow-/.test(SVG_ARTIFACT_CSP));
  });

  test("the SVG is shown only as an image, never parsed into a document", () => {
    const doc = buildSvgArtifactDoc(svgBase64);
    assert.ok(doc.includes(`<meta http-equiv="Content-Security-Policy" content="${SVG_ARTIFACT_CSP}">`));
    assert.ok(doc.includes(`<img alt="" src="data:image/svg+xml;base64,${svgBase64}">`));
    assert.ok(!doc.includes("<svg"));
    assert.ok(!doc.includes("<script"));
    assert.ok(!doc.includes("tracker.example"));
  });

  test("non-SVG content and malformed data never reach the frame", () => {
    const encode = (text: string) => encodeBase64(new TextEncoder().encode(text));
    assert.throws(() => buildSvgArtifactDoc(encode("<html><body>hi</body></html>")), /not an SVG/);
    assert.throws(() => buildSvgArtifactDoc(encode('<!DOCTYPE svg [<!ENTITY x "y">]><svg/>')), /not an SVG/);
    assert.throws(() => buildSvgArtifactDoc('PHN2Zz4="><script>alert(1)</script>'), /Invalid SVG/);
    assert.throws(() => buildSvgArtifactDoc(encodeBase64(new Uint8Array([0x3c, 0x73, 0x76, 0x67, 0x20, 0xff]))));
  });

  test("SVG document detection allows only a prolog before the root", () => {
    for (const ok of [
      "<svg/>",
      "<svg>",
      '﻿<?xml version="1.0"?><!-- c --><!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "u"><svg viewBox="0 0 1 1"/>',
    ]) {
      assert.equal(isSvgDocument(ok), true, ok);
    }
    for (const bad of ["<svgx/>", "<div><svg/></div>", "text <svg/>", "<!-- unterminated <svg/>", ""]) {
      assert.equal(isSvgDocument(bad), false, bad);
    }
  });
});

describe("artifact media checks", () => {
  test("renderable kinds are allowlisted and magic bytes must match", () => {
    assert.equal(artifactKind("image/png"), "image");
    assert.equal(artifactKind("video/mp4"), "video");
    assert.equal(artifactKind("model/gltf-binary"), "model");
    assert.equal(artifactKind("text/markdown"), "text");
    for (const unknown of ["text/html", "application/octet-stream", "image/gif", "constructor", "__proto__", null]) {
      assert.equal(artifactKind(unknown), null, String(unknown));
    }
    assert.equal(bytesMatchMime("image/png", PNG), true);
    assert.equal(bytesMatchMime("image/jpeg", PNG), false);
    assert.equal(bytesMatchMime("audio/wav", new TextEncoder().encode("RIFF\0\0\0\0WAVEfmt ")), true);
    assert.equal(bytesMatchMime("video/mp4", new TextEncoder().encode("\0\0\0 ftypisom")), true);
    assert.equal(bytesMatchMime("video/webm", PNG), false);
    assert.deepEqual(decodeBase64(encodeBase64(PNG)), PNG);
    assert.throws(() => decodeBase64("abc"));
  });

  test("latency reads naturally", () => {
    assert.equal(formatLatency(840), "840 ms");
    assert.equal(formatLatency(4100), "4.1 s");
    assert.equal(formatLatency(-1), "—");
  });
});

// ---------------------------------------------------------------------------
// Audio and PDF attachments

const ascii = (text: string) => new TextEncoder().encode(text);
/** A minimal RIFF/WAVE header followed by `extra` bytes. */
function wavBytes(extra = 8): Uint8Array {
  const bytes = new Uint8Array(12 + extra);
  bytes.set(ascii("RIFF"), 0);
  bytes.set(ascii("WAVE"), 8);
  return bytes;
}
const PDF_BYTES = ascii("%PDF-1.7\n%âãÏÓ\n1 0 obj\n<<>>\nendobj\n");

describe("audio and PDF attachment checks", () => {
  test("types come from the declared MIME, else the extension; images stay on the image path", () => {
    assert.equal(chatFileMime("talk.wav", "audio/wav"), "audio/wav");
    assert.equal(chatFileMime("talk.wav", "audio/x-wav"), "audio/x-wav");
    assert.equal(chatFileMime("talk.wav", "audio/wave"), "audio/wav");
    assert.equal(chatFileMime("talk.WAV", ""), "audio/wav");
    assert.equal(chatFileMime("scan.pdf", "application/pdf"), "application/pdf");
    assert.equal(chatFileMime("scan.PDF", "application/octet-stream"), "application/pdf");
    for (const [name, type] of [
      ["photo.png", "image/png"],
      ["song.mp3", "audio/mpeg"],
      ["notes.txt", "text/plain"],
      // A declared type wins over a misleading extension.
      ["fake.pdf", "image/png"],
      ["noext", ""],
    ] as const) {
      assert.equal(chatFileMime(name, type), null, `${name} ${type}`);
    }
  });

  test("WAV needs RIFF....WAVE and PDF needs %PDF- at the start", () => {
    const wav = validateChatFile({ name: "meeting.wav", type: "audio/wav", size: 0 }, wavBytes());
    assert.deepEqual(wav, { ok: true, name: "meeting.wav", mime: "audio/wav", kind: "audio", byte_len: 20 });
    const xwav = validateChatFile({ name: "m.wav", type: "audio/x-wav", size: 0 }, wavBytes());
    assert.equal(xwav.ok && xwav.mime, "audio/x-wav");
    const pdf = validateChatFile({ name: "report.pdf", type: "application/pdf", size: 0 }, PDF_BYTES);
    assert.deepEqual(pdf, { ok: true, name: "report.pdf", mime: "application/pdf", kind: "pdf", byte_len: PDF_BYTES.length });
    assert.equal(bytesMatchMime("application/pdf", PDF_BYTES), true);

    // A real DOM File keeps name and type as prototype getters.
    const domFile = new File([wavBytes()], "standup.wav", { type: "audio/wav" });
    assert.deepEqual(validateChatFile(domFile, wavBytes()), {
      ok: true,
      name: "standup.wav",
      mime: "audio/wav",
      kind: "audio",
      byte_len: 20,
    });
    assert.equal(chatFileProblem(new File([PDF_BYTES], "r.pdf", { type: "application/pdf" })), null);

    const webpAsWav = wavBytes();
    webpAsWav.set(ascii("WEBP"), 8);
    const spoofs: [string, string, Uint8Array, RegExp][] = [
      ["meeting.wav", "audio/wav", PDF_BYTES, /isn't a valid WAV file/],
      ["meeting.wav", "audio/wav", webpAsWav, /isn't a valid WAV file/],
      ["meeting.wav", "audio/wav", ascii("RIFF\0\0\0\0WAV"), /isn't a valid WAV file/],
      ["meeting.wav", "audio/wav", ascii("RIFX\0\0\0\0WAVEfmt "), /isn't a valid WAV file/],
      ["report.pdf", "application/pdf", PNG, /isn't a valid PDF document/],
      ["report.pdf", "application/pdf", wavBytes(), /isn't a valid PDF document/],
      ["report.pdf", "application/pdf", ascii(" %PDF-1.7"), /isn't a valid PDF document/],
      ["report.pdf", "application/pdf", ascii("%PDF1.7 no dash"), /isn't a valid PDF document/],
      ["report.pdf", "", ascii("%PD"), /isn't a valid PDF document/],
    ];
    for (const [name, type, bytes, error] of spoofs) {
      const result = validateChatFile({ name, type, size: 0 }, bytes);
      assert.equal(result.ok, false, `${name} ${new TextDecoder().decode(bytes.subarray(0, 12))}`);
      assert.match((result as { error: string }).error, error);
    }
    assert.match(
      (validateChatFile({ name: "song.mp3", type: "audio/mpeg", size: 0 }, ascii("ID3")) as { error: string }).error,
      /isn't a WAV audio file or PDF document/,
    );
  });

  test("25 MiB cap, checked before reading and again on the bytes read", () => {
    assert.equal(MAX_CHAT_FILE_BYTES, 25 * 1024 * 1024);
    assert.equal(chatFileProblem({ name: "a.wav", type: "audio/wav", size: MAX_CHAT_FILE_BYTES }), null);
    assert.match(
      chatFileProblem({ name: "a.wav", type: "audio/wav", size: MAX_CHAT_FILE_BYTES + 1 })!,
      /limited to 25 MiB/,
    );
    assert.match(chatFileProblem({ name: "a.pdf", type: "application/pdf", size: 0 })!, /is empty/);
    // The size the file claims never matters once its bytes are read.
    const atCap = new Uint8Array(MAX_CHAT_FILE_BYTES);
    atCap.set(ascii("%PDF-"));
    assert.equal(validateChatFile({ name: "a.pdf", type: "application/pdf", size: 1 }, atCap).ok, true);
    const over = new Uint8Array(MAX_CHAT_FILE_BYTES + 1);
    over.set(ascii("%PDF-"));
    const result = validateChatFile({ name: "a.pdf", type: "application/pdf", size: 1 }, over);
    assert.equal(result.ok, false);
    assert.match((result as { error: string }).error, /25\.0 MiB\. Audio and PDF attachments are limited to 25 MiB/);
  });

  test("names are single-line, bounded and free of hidden or delimiter characters", () => {
    const rlo = String.fromCharCode(0x202e);
    const zwsp = String.fromCharCode(0x200b);
    const lineSep = String.fromCharCode(0x2028);
    assert.equal(sanitizeAttachmentName(`evil${rlo}fdp.wav`), "evilfdp.wav");
    assert.equal(sanitizeAttachmentName(`a${zwsp}b${lineSep}c\n\td.pdf`), "ab c d.pdf");
    assert.equal(sanitizeAttachmentName('say "hi" [now] <x> `y` {z}.wav'), "say hi now x y z.wav");
    assert.equal(sanitizeAttachmentName("C:\\Users\\me\\Desktop\\memo.pdf"), "memo.pdf");
    assert.equal(sanitizeAttachmentName("/tmp/../../etc/clip.wav"), "clip.wav");
    assert.equal(sanitizeAttachmentName("   "), "attachment");
    assert.equal(sanitizeAttachmentName(undefined), "attachment");
    const long = sanitizeAttachmentName(`${"x".repeat(200)}.pdf`);
    assert.equal(Array.from(long).length, MAX_ATTACHMENT_NAME_CHARS);
    assert.ok(long.endsWith("….pdf"));
    // Errors quote the sanitized name, never the raw one.
    const error = chatFileProblem({ name: `x${rlo}.exe`, type: "", size: 10 })!;
    assert.ok(!error.includes(rlo));
  });

  test("Tor mode and Public Pool chats refuse files; private chats accept them", () => {
    assert.match(chatFileAttachmentBlocked({ torLocked: true, publicPoolChat: false })!, /Tor mode/);
    assert.match(chatFileAttachmentBlocked({ torLocked: true, publicPoolChat: true })!, /Tor mode/);
    assert.match(chatFileAttachmentBlocked({ torLocked: false, publicPoolChat: true })!, /private model/);
    assert.equal(chatFileAttachmentBlocked({ torLocked: false, publicPoolChat: false }), null);
  });
});

const PNG_URL = `data:image/png;base64,${encodeBase64(PNG)}`;
const WAV_B64 = encodeBase64(wavBytes());
const PDF_B64 = encodeBase64(PDF_BYTES);

function file(ref: string, mime: string, base64?: string, name = `${ref}.bin`): ChatFileAttachment {
  return { ref, name, mime, byte_len: 20, ...(base64 ? { base64 } : {}) };
}

describe("capability input refs", () => {
  test("image, audio and PDF refs number stably across turns and the pending turn", () => {
    const speech: CapabilityArtifact = {
      capability_id: "audio.speak",
      model_id: "piper",
      output_mime: "audio/wav",
      output_base64: WAV_B64,
      artifact_sha256: SHA,
      byte_len: 20,
      route: "local",
      verification: "local",
      provider_name: "LUCID",
      latency_ms: 10,
    };
    const history: CapabilityInputMessage[] = [
      { role: "user", images: [PNG_URL], files: [file("audio-1", "audio/wav", WAV_B64, "standup.wav")] },
      { role: "assistant", capabilityArtifacts: [{ artifact: speech, ref: "artifact-1" }] },
      // A WebP still takes a number, though no capability can read it.
      { role: "user", images: ["data:image/webp;base64,UklGRg=="], files: [file("pdf-1", "application/pdf", PDF_B64)] },
    ];
    const pending = assignChatFileRefs(history, [
      { name: "b.wav", mime: "audio/x-wav", byte_len: 20, base64: WAV_B64 },
      { name: "c.pdf", mime: "application/pdf", byte_len: 20, base64: PDF_B64 },
      { name: "d.wav", mime: "audio/wav", byte_len: 20, base64: WAV_B64 },
    ]);
    assert.deepEqual(pending.map((f) => f.ref), ["audio-2", "pdf-2", "audio-3"]);
    const inputs = collectCapabilityInputs(history, { images: [PNG_URL], files: pending });
    assert.deepEqual(
      inputs.map((input) => input.ref),
      ["image-1", "audio-1", "artifact-1", "pdf-1", "image-3", "audio-2", "pdf-2", "audio-3"],
    );
    assert.equal(inputs.find((input) => input.ref === "audio-1")!.label, "audio file standup.wav attached by the user");
    assert.equal(inputs.find((input) => input.ref === "pdf-2")!.mime, "application/pdf");

    // Once sent, the same files keep the same refs on the next turn.
    const next = [...history, { role: "user", images: [PNG_URL], files: pending }];
    assert.deepEqual(
      collectCapabilityInputs(next).map((input) => input.ref),
      ["image-1", "audio-1", "artifact-1", "pdf-1", "image-3", "audio-2", "pdf-2", "audio-3"],
    );
    assert.deepEqual(assignChatFileRefs(next, [{ name: "e.pdf", mime: "application/pdf", byte_len: 1 }]).map((f) => f.ref), ["pdf-3"]);
  });

  test("files reopened from history keep their numbers but offer no bytes", () => {
    const reopened = restoreChatFiles(storeChatFiles([file("audio-4", "audio/wav", WAV_B64, "old.wav")]));
    assert.deepEqual(reopened, [{ ref: "audio-4", name: "old.wav", mime: "audio/wav", byte_len: 20 }]);
    const history: CapabilityInputMessage[] = [{ role: "user", files: reopened }];
    assert.deepEqual(collectCapabilityInputs(history), []);
    // The next audio file never reuses a reopened ref.
    assert.deepEqual(assignChatFileRefs(history, [{ name: "n.wav", mime: "audio/wav", byte_len: 1 }]).map((f) => f.ref), ["audio-5"]);
  });

  test("a stopped or failed turn offers its files, images and artifacts to no later turn", () => {
    const speech: CapabilityArtifact = {
      capability_id: "audio.speak",
      model_id: "piper",
      output_mime: "audio/wav",
      output_base64: WAV_B64,
      artifact_sha256: SHA,
      byte_len: 20,
      route: "local",
      verification: "local",
      provider_name: "LUCID",
      latency_ms: 10,
    };
    const stoppedUser: CapabilityInputMessage = {
      role: "user",
      inHistory: false,
      images: [PNG_URL],
      files: [file("audio-2", "audio/wav", WAV_B64, "secret-call.wav")],
    };
    const stoppedReply: CapabilityInputMessage = {
      role: "assistant",
      inHistory: false,
      capabilityArtifacts: [{ artifact: speech, ref: "artifact-1" }],
    };
    const history: CapabilityInputMessage[] = [
      { role: "user", inHistory: true, files: [file("audio-1", "audio/wav", WAV_B64, "standup.wav")] },
      { role: "assistant", inHistory: true },
      stoppedUser,
      stoppedReply,
    ];
    const later = collectCapabilityInputs(history, { images: [PNG_URL], files: [file("pdf-1", "application/pdf", PDF_B64)] });
    assert.deepEqual(later.map((input) => input.ref), ["audio-1", "image-1", "pdf-1"]);
    assert.ok(!JSON.stringify(later).includes("secret-call.wav"));
    // The turn in progress is not in history yet, but its own inputs stay usable.
    assert.deepEqual(
      collectCapabilityInputs(history, {}, [stoppedUser, stoppedReply]).map((input) => input.ref),
      ["audio-1", "image-1", "audio-2", "artifact-1"],
    );
    // Refs a stopped turn took are never handed out again.
    assert.deepEqual(assignChatFileRefs(history, [{ name: "n.wav", mime: "audio/wav", byte_len: 1 }]).map((f) => f.ref), ["audio-3"]);
  });

  test("refs stop at the stored range instead of minting invalid ones", () => {
    const history: CapabilityInputMessage[] = [{ role: "user", files: [file("pdf-9998", "application/pdf")] }];
    const pdf = { name: "x.pdf", mime: "application/pdf", byte_len: 1 };
    // `pdf-10000` would fail every later check and vanish from storage.
    assert.throws(() => assignChatFileRefs(history, [pdf, pdf]), /PDF.*start a new chat/i);
    assert.equal(MAX_CHAT_FILE_REF, 9999);
    const last = assignChatFileRefs(history, [pdf]);
    assert.deepEqual(last.map((f) => f.ref), ["pdf-9999"]);
    assert.ok(isChatFileRef(last[0]!.ref, "application/pdf"));
    assert.equal(chatFileRefProblem(history, [pdf]), null);
    assert.match(chatFileRefProblem(history, [pdf, pdf]) ?? "", /start a new chat/i);
    // Each kind has its own range.
    assert.deepEqual(assignChatFileRefs(history, [{ name: "a.wav", mime: "audio/wav", byte_len: 1 }]).map((f) => f.ref), ["audio-1"]);
    const full: CapabilityInputMessage[] = [{ role: "user", files: [file("audio-9999", "audio/wav")] }];
    assert.throws(() => assignChatFileRefs(full, [{ name: "a.wav", mime: "audio/wav", byte_len: 1 }]), /audio/i);
    assert.equal(chatFileRefProblem(full, []), null);
  });

  test("malformed, mismatched, duplicate or assistant-side file refs are never offered", () => {
    const history: CapabilityInputMessage[] = [
      {
        role: "user",
        files: [
          file("pdf-1", "audio/wav", WAV_B64),
          file("audio-0", "audio/wav", WAV_B64),
          file("image-1", "audio/wav", WAV_B64),
          file("audio-1", "audio/mpeg", WAV_B64),
          file("audio-2", "audio/wav", "not base64!"),
          file("audio-3", "audio/wav", WAV_B64),
          file("audio-3", "audio/wav", WAV_B64),
        ],
      },
      { role: "assistant", files: [file("pdf-9", "application/pdf", PDF_B64)] },
    ];
    assert.deepEqual(collectCapabilityInputs(history).map((input) => input.ref), ["audio-3"]);
  });

  test("only the manifest metadata is stored; restored entries are re-checked", () => {
    const stored = storeChatFiles([file("audio-1", "audio/wav", WAV_B64, "a.wav"), file("pdf-1", "application/pdf", PDF_B64, "b.pdf")]);
    assert.deepEqual(stored, [
      { ref: "audio-1", name: "a.wav", mime: "audio/wav", byte_len: 20 },
      { ref: "pdf-1", name: "b.pdf", mime: "application/pdf", byte_len: 20 },
    ]);
    assert.ok(!JSON.stringify(stored).includes(WAV_B64));
    assert.ok(!JSON.stringify(stored).includes(PDF_B64));
    assert.equal(storeChatFiles([]), undefined);
    assert.equal(storeChatFiles(undefined), undefined);
    assert.deepEqual(
      restoreChatFiles([
        { ref: "audio-1", name: "ok.wav", mime: "audio/wav", byte_len: 5 },
        { ref: "pdf-1", name: "x.pdf", mime: "audio/wav", byte_len: 5 },
        { ref: "pdf-2", name: "x.pdf", mime: "application/pdf", byte_len: 0 },
        { ref: "pdf-3", name: "x.pdf", mime: "application/pdf", byte_len: MAX_CHAT_FILE_BYTES + 1 },
        { ref: "pdf-4", name: "x.pdf", mime: "application/pdf", byte_len: 5, base64: PDF_B64 },
        "junk",
      ]),
      [
        { ref: "audio-1", name: "ok.wav", mime: "audio/wav", byte_len: 5 },
        // Bytes in a stored entry are ignored, never revived.
        { ref: "pdf-4", name: "x.pdf", mime: "application/pdf", byte_len: 5 },
      ],
    );
    assert.equal(restoreChatFiles("audio-1"), undefined);
  });

  test("tools list the files they can read; definitions carry refs, never bytes", () => {
    const providers = catalog(
      entry({ capability_id: "audio.transcribe", output_mime: "text/plain", input_mimes: ["audio/wav", "audio/x-wav"] }),
      entry({ capability_id: "document.ocr", output_mime: "text/markdown", input_mimes: ["image/png", "application/pdf"] }),
    );
    const inputs = collectCapabilityInputs([], {
      images: [PNG_URL],
      files: [file("audio-1", "audio/x-wav", WAV_B64, "call.wav"), file("pdf-1", "application/pdf", PDF_B64, "scan.pdf")],
    });
    const tools = meshToolDefinitions(providers, { localOnly: false, inputs });
    assert.deepEqual(tools.map((tool) => tool.name), ["mesh_transcribe", "mesh_ocr"]);
    assert.deepEqual(definitionOf(tools[0]!).parameters.properties.input.enum, ["audio-1"]);
    assert.deepEqual(definitionOf(tools[1]!).parameters.properties.input.enum, ["image-1", "pdf-1"]);
    const json = JSON.stringify(tools);
    assert.ok(json.includes("call.wav") && json.includes("scan.pdf"));
    for (const bytes of [WAV_B64, PDF_B64, encodeBase64(PNG)]) assert.ok(!json.includes(bytes));
    // The parsed call carries the bytes to the capability, not to the model.
    const parsed = parseMeshToolCall("mesh_ocr", { input: "pdf-1" }, inputs, { catalog: providers, localOnly: false });
    assert.deepEqual(parsed.input, { ref: "pdf-1", label: "PDF document scan.pdf attached by the user", mime: "application/pdf", base64: PDF_B64 });
  });

  test("Local Only offers a file only to providers on this device", () => {
    const circleOnly = catalog(
      entry({ capability_id: "audio.transcribe", output_mime: "text/plain", input_mimes: ["audio/wav"], route: "trusted-circle", source: "peer" }),
    );
    const inputs = collectCapabilityInputs([], { files: [file("audio-1", "audio/wav", WAV_B64)] });
    assert.deepEqual(meshToolDefinitions(circleOnly, { localOnly: true, inputs }), []);
    assert.throws(
      () => parseMeshToolCall("mesh_transcribe", { input: "audio-1" }, inputs, { catalog: circleOnly, localOnly: true }),
      /needs an input from this chat: none available/,
    );
    assert.deepEqual(meshToolDefinitions(circleOnly, { localOnly: false, inputs }).map((tool) => tool.name), ["mesh_transcribe"]);
    const local = catalog(entry({ capability_id: "audio.transcribe", output_mime: "text/plain", input_mimes: ["audio/wav"] }));
    assert.deepEqual(meshToolDefinitions(local, { localOnly: true, inputs }).map((tool) => tool.name), ["mesh_transcribe"]);
    // A file over the provider's own limit is not offered to it.
    const small = catalog(entry({ capability_id: "audio.transcribe", output_mime: "text/plain", input_mimes: ["audio/wav"], max_input_bytes: 10 }));
    assert.deepEqual(meshToolDefinitions(small, { localOnly: true, inputs }), []);
  });
});

describe("attachment memory and privacy guards", () => {
  const MIB = 1024 * 1024;
  const held = (ref: string, mime: string, byte_len: number, base64?: string): ChatFileAttachment => ({
    ref,
    name: `${ref}.bin`,
    mime,
    byte_len,
    ...(base64 ? { base64 } : {}),
  });

  test("a chat holds at most 64 MiB of audio and PDF bytes, sent and pending together", () => {
    assert.equal(MAX_HELD_CHAT_FILE_BYTES, 64 * MIB);
    const messages = [
      { files: [held("audio-1", "audio/wav", 24 * MIB, WAV_B64)] },
      // Reopened from history: no bytes in memory.
      { files: [held("pdf-1", "application/pdf", 25 * MIB)] },
      { files: [held("pdf-2", "application/pdf", 20 * MIB, PDF_B64)] },
    ];
    const pending = [{ byte_len: 10 * MIB, base64: PDF_B64 }];
    assert.equal(heldChatFileBytes(messages, pending), 54 * MIB);
    const next = (size: number) => ({ name: "big.pdf", type: "application/pdf", size });
    assert.equal(chatFileBudgetProblem(next(10 * MIB), 54 * MIB), null);
    assert.match(chatFileBudgetProblem(next(10 * MIB + 1), 54 * MIB) ?? "", /64 MiB/);
    assert.match(chatFileBudgetProblem(next(1), 64 * MIB) ?? "", /compact|new chat/i);
  });

  test("a chat with audio or PDF attachments can't send or compact on the Public Pool", () => {
    const reopened = [{ role: "user", files: [held("pdf-1", "application/pdf", 10)] }];
    assert.equal(chatHasFileAttachments(reopened), true);
    assert.equal(chatHasFileAttachments([{ role: "user" }, { role: "assistant", files: [] }]), false);
    assert.match(publicPoolChatBlocked({ publicPoolChat: true, messages: reopened }) ?? "", /new chat/i);
    assert.equal(publicPoolChatBlocked({ publicPoolChat: false, messages: reopened }), null);
    assert.equal(publicPoolChatBlocked({ publicPoolChat: true, messages: [{ role: "user" }] }), null);
  });

  test("regenerating a reopened message refuses instead of dropping its attachments", () => {
    assert.match(regenerateAttachmentProblem([held("pdf-1", "application/pdf", 10)]) ?? "", /attach/i);
    assert.equal(regenerateAttachmentProblem([held("pdf-1", "application/pdf", 10, PDF_B64)]), null);
    assert.equal(regenerateAttachmentProblem(undefined), null);
  });

  test("/image can't send while audio or PDF files are pending", () => {
    assert.match(imageCommandAttachmentProblem({ images: 0, files: 1 }) ?? "", /audio and PDF/);
    assert.match(imageCommandAttachmentProblem({ images: 1, files: 0 }) ?? "", /reference picker/);
    assert.equal(imageCommandAttachmentProblem({ images: 0, files: 0 }), null);
  });
});

describe("attachment intake", () => {
  const MIB = 1024 * 1024;
  const tick = () => new Promise<void>((resolve) => setTimeout(resolve, 1));
  function deferred<T>() {
    let resolve!: (value: T) => void;
    const promise = new Promise<T>((done) => (resolve = done));
    return { promise, resolve };
  }
  function composer(overrides: Record<string, unknown> = {}) {
    const pending: string[] = [];
    const reads: string[] = [];
    const host = {
      limit: 4,
      pendingCount: () => pending.length,
      blocked: (): string | null => null,
      read: async (name: string) => {
        reads.push(name);
        await tick();
        return name;
      },
      accept: (item: string) => {
        pending.push(item);
      },
      fullMessage: "full",
      partialMessage: (count: number) => `first ${count}`,
      ...overrides,
    };
    return { pending, reads, host };
  }

  test("concurrent drops never exceed the per-message limit", async () => {
    const intake = new AttachmentIntake();
    const { pending, host } = composer();
    const first = intake.attach(["a", "b", "c"], host);
    const second = intake.attach(["d", "e", "f"], host);
    assert.equal(intake.inFlight, 4);
    assert.deepEqual(await Promise.all([first, second]), [null, "first 1"]);
    // Reads interleave, so order follows completion; the set is what matters.
    assert.deepEqual([...pending].sort(), ["a", "b", "c", "d"]);
    assert.equal(await intake.attach(["g"], host), "full");
    assert.equal(intake.inFlight, 0);
  });

  test("reads that finish after a thread switch are discarded", async () => {
    const intake = new AttachmentIntake();
    const gate = deferred<string>();
    const { pending, host } = composer({ read: () => gate.promise });
    const run = intake.attach(["a", "b"], host);
    intake.reset();
    gate.resolve("a");
    assert.equal(await run, null);
    assert.deepEqual(pending, []);
    assert.equal(intake.inFlight, 0);
  });

  test("a chat that became blocked mid-read receives nothing", async () => {
    const intake = new AttachmentIntake();
    const gate = deferred<string>();
    let blocked: string | null = null;
    const { pending, reads, host } = composer({
      blocked: () => blocked,
      read: (name: string) => {
        reads.push(name);
        return gate.promise;
      },
    });
    const run = intake.attach(["a", "b"], host);
    blocked = "Public Pool chats can't take audio or PDF files.";
    gate.resolve("a");
    assert.equal(await run, "Public Pool chats can't take audio or PDF files.");
    assert.deepEqual(pending, []);
    assert.deepEqual(reads, ["a"]);
    assert.equal(intake.inFlight, 0);
  });

  test("reads in flight count against the memory budget", async () => {
    const intake = new AttachmentIntake();
    let heldBytes = 0;
    const { pending, host } = composer({
      accept: (item: string) => {
        pending.push(item);
        heldBytes += 40 * MIB;
      },
      budget: {
        size: () => 40 * MIB,
        held: () => heldBytes,
        problem: (name: string, total: number) => chatFileBudgetProblem({ name, type: "application/pdf", size: 40 * MIB }, total),
      },
    });
    const results = await Promise.all([intake.attach(["one.pdf"], host), intake.attach(["two.pdf"], host)]);
    assert.equal(results[0], null);
    assert.match(results[1] ?? "", /64 MiB/);
    assert.deepEqual(pending, ["one.pdf"]);
    assert.equal(intake.inFlight, 0);
  });

  test("a file that fails its checks is reported; the rest still attach", async () => {
    const intake = new AttachmentIntake();
    const { pending, host } = composer({
      read: async (name: string) => {
        await tick();
        if (name === "bad.pdf") throw new Error("“bad.pdf” isn't a valid PDF document.");
        return name;
      },
    });
    assert.equal(await intake.attach(["ok.wav", "bad.pdf", "ok.pdf"], host), "“bad.pdf” isn't a valid PDF document.");
    assert.deepEqual(pending, ["ok.wav", "ok.pdf"]);
    assert.equal(intake.inFlight, 0);
  });
});

describe("Mesh pill summary", () => {
  const PEER_ID = "12D3KooWQYhTNQdmr3ArTeUHRYzFg94BKyTkoWBDWez9kSCVe2Xo";
  const raw = (overrides: Partial<CapabilityEntry>) => entry(overrides);

  test("groups capabilities this chat has a tool for by route, most private first", () => {
    const summary = summarizeMeshCapabilities(
      normalizeCapabilityCatalog(
        catalog(
          raw({ capability_id: "audio.transcribe", output_mime: "text/plain", input_mimes: ["audio/wav"], provider_name: "Racksworth" }),
          raw({ capability_id: "document.ocr", output_mime: "text/markdown", input_mimes: ["application/pdf"], provider_name: "Racksworth" }),
          raw({ capability_id: "image.generate", output_mime: "image/png", provider_name: "LUMEN", source: "native" }),
          raw({ capability_id: "image.generate", output_mime: "image/png", provider_name: "Racksworth" }),
          raw({ capability_id: "audio.speak", output_mime: "audio/wav", route: "trusted-circle", source: "peer", provider_name: "Studio Mac" }),
          raw({ capability_id: "audio.transcribe", output_mime: "text/plain", route: "trusted-circle", source: "peer", provider_name: "Kitchen iMac" }),
          raw({ capability_id: "video.generate", output_mime: "video/mp4", route: "public-pool", source: "peer", provider_name: "Public capability provider" }),
          // Not routable: never counted.
          raw({ capability_id: "image.upscale", output_mime: "image/webp" }),
          // Routable, but chat has no tool for it.
          raw({ capability_id: "image.describe", output_mime: "text/plain", input_mimes: ["image/png"] }),
        ),
      ),
      { localOnly: false },
    );
    assert.equal(summary.count, 5);
    assert.equal(summary.paused, false);
    assert.equal(summary.hiddenByLocalOnly, 0);
    assert.deepEqual(
      summary.groups.map((group) => [group.label, group.items.map((item) => `${item.label}: ${item.providers.join(", ")}`)]),
      [
        ["Local", ["Image generation: LUMEN, Racksworth", "OCR: Racksworth", "Transcription: Racksworth"]],
        ["Trusted Circle", ["Speech: Trusted Circle peer", "Transcription: Trusted Circle peer"]],
        ["Public Pool", ["Video: Public Pool provider"]],
      ],
    );
    // With chat image generation off, image providers don't count.
    const noImages = summarizeMeshCapabilities(
      catalog(raw({ capability_id: "image.generate", output_mime: "image/png" }), raw({ capability_id: "text.translate", output_mime: "text/plain" })),
      { localOnly: false, imageTool: false },
    );
    assert.equal(noImages.count, 1);
    assert.deepEqual(noImages.groups[0]!.items.map((item) => item.capability_id), ["text.translate"]);
  });

  test("Local Only shows only this device and says how much it hides", () => {
    const summary = summarizeMeshCapabilities(
      catalog(
        raw({ capability_id: "audio.transcribe", output_mime: "text/plain" }),
        raw({ capability_id: "audio.speak", output_mime: "audio/wav", route: "trusted-circle", source: "peer" }),
        raw({ capability_id: "video.generate", output_mime: "video/mp4", route: "public-pool", source: "peer" }),
      ),
      { localOnly: true },
    );
    assert.equal(summary.count, 1);
    assert.deepEqual(summary.groups.map((group) => group.route), ["local"]);
    assert.equal(summary.hiddenByLocalOnly, 2);
    assert.deepEqual(summarizeMeshCapabilities(catalog(), { localOnly: false }), {
      count: 0,
      groups: [],
      hiddenByLocalOnly: 0,
      paused: false,
    });
  });

  test("a Public Pool chat shows Mesh as paused, never as an active count", () => {
    const providers = catalog(
      raw({ capability_id: "audio.transcribe", output_mime: "text/plain" }),
      raw({ capability_id: "audio.speak", output_mime: "audio/wav", route: "trusted-circle", source: "peer" }),
    );
    assert.deepEqual(summarizeMeshCapabilities(providers, { localOnly: false, publicPoolChat: true }), {
      count: 0,
      groups: [],
      hiddenByLocalOnly: 0,
      paused: true,
    });
    assert.equal(summarizeMeshCapabilities(providers, { localOnly: true, publicPoolChat: true }).count, 0);
  });

  test("remote providers show a route label, never a provider-chosen string", () => {
    const leaks = [
      PEER_ID,
      `Studio ${PEER_ID}`,
      "QmYwAPJzv5CZsnA625s3Xf2nemtYgPpHdWEz79ojWnPbdG",
      "192.168.1.20",
      "node at 10.0.0.7:4001",
      "/ip4/100.64.0.9/tcp/4001",
      "fe80::1",
      // Not address-shaped, still not ours to show.
      "Michael's MacBook Pro",
      "Call +1 555 0100 to verify",
      "alice@example.com",
    ];
    const ids = ["audio.transcribe", "document.ocr", "audio.speak", "text.translate", "music.generate"];
    const entries = leaks.map((provider_name, i) =>
      raw({
        capability_id: ids[i % ids.length]!,
        output_mime: ids[i % ids.length] === "audio.speak" || ids[i % ids.length] === "music.generate" ? "audio/wav" : "text/plain",
        route: i % 2 === 0 ? "trusted-circle" : "public-pool",
        source: "peer",
        provider_name,
      }),
    );
    const summary = summarizeMeshCapabilities(normalizeCapabilityCatalog(catalog(...entries)), { localOnly: false });
    assert.ok(summary.count > 0);
    const shown = JSON.stringify(summary);
    for (const leak of [PEER_ID, "QmYwAPJzv5", "192.168", "10.0.0.7", "100.64.0.9", "/ip4/", "fe80", "MacBook", "555 0100", "alice@"]) {
      assert.ok(!shown.includes(leak), leak);
    }
    assert.deepEqual(
      [...new Set(summary.groups.flatMap((group) => group.items.flatMap((item) => item.providers)))].sort(),
      ["Public Pool provider", "Trusted Circle peer"],
    );
    for (const name of ["Racksworth", "Kitchen iMac", "LUMEN"]) {
      assert.equal(displayProviderName({ provider_name: name, route: "trusted-circle" }), "Trusted Circle peer");
      assert.equal(displayProviderName({ provider_name: name, route: "public-pool" }), "Public Pool provider");
      // Names are shown only for this device's own providers, e.g. a bridged studio.
      assert.equal(displayProviderName({ provider_name: name, route: "local" }), name);
    }
    assert.equal(displayProviderName({ provider_name: "  ", route: "local" }), "This device");
    assert.equal(displayProviderName({ provider_name: PEER_ID, route: "local" }), "This device");
  });

  test("artifact provenance and tool results use the same safe provider label", () => {
    const outcome = normalizeInvokeOutcome(
      okOutcome({ route: "public-pool", verification: "canary-qualified", provider_name: "Call +1 555 0100" }),
      { capability_id: "audio.speak", params: {}, allow_public_pool: true },
    );
    if (outcome.status !== "ok") return assert.fail();
    assert.equal(displayProviderName(outcome.artifact), "Public Pool provider");
    assert.equal(JSON.parse(capabilityToolResult(outcome.artifact, "artifact-1")).provider, "Public Pool provider");
  });
});
