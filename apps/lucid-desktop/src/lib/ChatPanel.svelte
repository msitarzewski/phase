<script lang="ts">
  import { onDestroy, onMount, type Snippet } from "svelte";
  import { lucidApi, type TelemetryPayload } from "./api";
  import {
    applyDollarSelection,
    detectDollarToken,
    extractLeadingDollarAgent,
    formatAgencySystemBlock,
    getAgencyCatalog,
    getDivisionMeta,
    rankAgencyAgents,
    type AgencyAgent,
    type DollarToken,
  } from "./agencyAgents";
  import {
    AttachmentIntake,
    EMPTY_CAPABILITY_CATALOG,
    IMAGE_PROMPT_MAX_BYTES,
    IMAGE_SEED_MAX,
    IMAGE_TOOL_NAME,
    MAX_PENDING_FILES,
    MESH_TOOL_SOURCE,
    assignChatFileRefs,
    buildProvenanceRecord,
    capabilityApi,
    capabilityIdForTool,
    capabilityLabel,
    capabilityRouteLabel,
    capabilityToolResult,
    capabilityVerificationLabel,
    chatFileAttachmentBlocked,
    chatFileBudgetProblem,
    chatFileKind,
    chatFileMime,
    chatFileProblem,
    chatFileRefProblem,
    chatHasFileAttachments,
    chatHistoryApi,
    answerToolSearch,
    chooseImageBackend,
    collectCapabilityInputs,
    displayProviderName,
    evidenceVerificationLabel,
    extractLeakedReActToolCall,
    fitRequest,
    finishMcpToolCall,
    formatProvenanceToolsBadge,
    formatToolArguments,
    heldChatFileBytes,
    imageCommandAttachmentProblem,
    isEvidenceVerified,
    isNeverAlwaysAllowTool,
    isPublicPoolChat,
    meshToolDefinitions,
    parseImageToolArgs,
    parseMeshToolCall,
    planToolSearch,
    publicPoolChatBlocked,
    publicSpilloverPrompt,
    regenerateAttachmentProblem,
    canContinueReply,
    replyTruncated,
    renderStructuredOutput,
    runCapabilityWithConsent,
    mergeTurnEvidence,
    newUuid,
    PUBLIC_POOL_DISCLOSURE,
    PUBLIC_TOOL_REFUSAL,
    TOOL_SEARCH_NAME,
    toolDefinitionName,
    turnScopeProblem,
    withLoadedTools,
    restoreChatFiles,
    restoreStoredEvidence,
    routeLabel,
    routePermitsLocalTools,
    sanitizeAttachmentName,
    storeChatFiles,
    storeEvidence,
    streamChatMessage,
    summarizeMeshCapabilities,
    toolArgsPreview,
    toolsHubApi,
    validateChatFile,
    type CapabilityArtifact,
    type CapabilityCatalog,
    type CapabilityInputRef,
    type ChatFileAttachment,
    type ChatEvidence,
    type ChatHistoryConfig,
    type ChatRequestMessage,
    type ChatThreadSummary,
    type ChatToolCall,
    type ChatUsage,
    type MeshToolSpec,
    type ParsedCapabilityCall,
    type RenderedEntry,
    type StoredChatMessage,
    type StoredChatThread,
    type ToolApprovalGrant,
    type ToolArgsPreview,
    type ToolSearchPlan,
    type TurnScope,
    type ToolsHubSnapshot,
  } from "./chatClient";
  import {
    MCP_TEXT_LIMIT,
    buildMcpResponses,
    normalizeMcpForms,
    type McpAction,
    type McpForm,
    type McpInputRequired,
    type McpResponses,
  } from "./mcpElicitation";
  import { generateImage, lumenApi, type LumenStatus, type LumenResult } from "./lumenClient";
  import { encodeBase64 } from "./capabilityArtifacts";
  import { formatBytes } from "./format";
  import {
    attachmentFromPrompt,
    attachmentFromResource,
    chatHasMcpContext,
    defaultMcpContextPrompt,
    expandUriTemplate,
    listMcpContextSources,
    mcpContextAddProblem,
    mcpContextAllowed,
    mcpContextPublicPoolBlocked,
    mcpInstructionBlocks,
    mcpServersChanged,
    promptArgumentFields,
    rankSlashCommands,
    regenerateMcpContextProblem,
    resolvePromptArguments,
    restoreMcpContext,
    restoredMcpPrivacy,
    slashCommandQuery,
    slashEnterSends,
    storeMcpContext,
    withMcpContext,
    type McpContextAttachment,
    type McpInputField,
    type McpPromptOption,
    type McpResourceOption,
    type McpTemplateOption,
    type SlashCommandItem,
  } from "./mcpContext";
  import {
    aboutLucid,
    DEFAULT_IMAGE_TOKENS,
    DEFAULT_OUTPUT_TOKENS,
    KEEP_RECENT_TURNS,
    SUMMARY_MAX_OUTPUT_TOKENS,
    applyCalibration,
    buildCompactionRequest,
    buildWireMessages,
    calibrateFromRequest,
    cleanSummary,
    contextBudget,
    contextOverflowMessage,
    estimateMessageTokens,
    estimateRequestTokens,
    estimateTokensFromChars,
    formatTokenCount,
    measureContextUsage,
    normalizeContextSize,
    planCompaction,
    releaseCompactedFiles,
    replyReserve,
    replyTokensForRequest,
    toolRoom,
    withAttachmentManifest,
    withLocalTime,
    type ContextUsage,
    type TranscriptMessageKind,
  } from "./contextManager";
  import CapabilityArtifactCard from "./CapabilityArtifactCard.svelte";
  import RichMessage from "./RichMessage.svelte";
  import ToolsHubModal from "./ToolsHubModal.svelte";

  const MAX_TOOL_ROUNDS = 6;
  /** Extra rounds a turn may spend on only loading tools. */
  const MAX_SEARCH_ROUNDS = 4;
  const MAX_PENDING_IMAGES = 4;
  const ALLOWED_IMAGE_MIMES = new Set([
    "image/png",
    "image/jpeg",
    "image/jpg",
    "image/webp",
    "image/gif",
  ]);
  // Formats llama-server's stb_image decoder accepts natively without re-encoding.
  // WebP is decoded in the WebView and transcoded to PNG/JPEG before sending.
  const BACKEND_NATIVE_IMAGE_MIMES = new Set([
    "image/png",
    "image/jpeg",
    "image/gif",
  ]);
  const MAX_RAW_UPLOAD_BYTES = 20 * 1024 * 1024;
  // Keeps each attached screenshot crisp while fitting comfortably inside both
  // local HTTP and the 256 KiB encrypted Noise peer-relay envelope.
  const TARGET_MAX_IMAGE_CHARS = 150_000;

  interface PendingImage {
    id: string;
    name: string;
    dataUrl: string;
    width: number;
    height: number;
    kb: number;
  }

  /** A checked WAV or PDF file waiting in the composer; its ref is given at send. */
  interface PendingFile extends Omit<ChatFileAttachment, "ref"> {
    id: string;
    base64: string;
  }

  interface ToolCallActivity {
    id: string;
    name: string;
    arguments: unknown;
    source: string;
    status: "pending" | "running" | "done" | "denied" | "error";
    output?: string;
  }

  type ToolApprovalDecision = "once" | "session" | "always" | "deny";

  interface PendingApproval {
    call: ChatToolCall;
    displayName: string;
    source: string;
    isRemote: boolean;
    /** The complete arguments on the card; an approved call runs exactly these. */
    preview: ToolArgsPreview;
    /** Browser navigation and page-script tools are never allowed for every chat. */
    neverAlways: boolean;
    resolve: (decision: ToolApprovalDecision) => void;
  }

  interface MeshArtifactItem {
    artifact: CapabilityArtifact;
    /** How tools refer to it, e.g. `artifact-2`. */
    ref: string;
  }

  /** Inputs asked for before an MCP prompt or resource template is fetched. */
  type McpContextForm = {
    fields: McpInputField[];
    values: Record<string, string>;
    problem: string | null;
  } & (
    | { kind: "prompt"; prompt: McpPromptOption }
    | { kind: "template"; template: McpTemplateOption }
  );

  interface ChatMessage extends ChatRequestMessage {
    inHistory: boolean;
    evidence?: ChatEvidence | null;
    shardSummary?: string | null;
    status?: "streaming" | "complete" | "stopped" | "interrupted";
    statusMessage?: string | null;
    toolActivities?: ToolCallActivity[];
    /** Number of tools offered to the model on this turn (null for legacy saved turns). */
    toolsOffered?: number | null;
    model?: string | null;
    usage?: ChatUsage | null;
    generatedImages?: LumenResult[];
    /** Audio and PDF attachments on a user message (bytes kept in memory only). */
    files?: ChatFileAttachment[];
    /** MCP resources and prompts on a user message (text kept in memory only). */
    mcpContext?: McpContextAttachment[];
    /** Verified capability mesh artifacts shown inline in this reply (not persisted). */
    capabilityArtifacts?: MeshArtifactItem[];
    /** `compaction`: a summary that stands in for earlier turns on the wire. */
    kind?: TranscriptMessageKind;
    /** The reply stopped at the output token limit (offers Continue). */
    truncated?: boolean;
    /** How the context guard shaped this turn's request, when it had to. */
    contextNote?: string | null;
  }

  interface Props {
    models: string[];
    visionModels?: string[];
    initialModel?: string | null;
    onCopy: (text: string, label: string) => Promise<void>;
    onClose?: () => void;
    onOpenSettings?: () => void;
    onOpenImageSettings?: () => void;
    lumenToolsEnabled?: boolean;
    lumenRefreshKey?: number;
    headerRight?: Snippet;
    historyVersion?: number;
    bare?: boolean;
    consumerMode?: boolean;
    torActive?: boolean;
    /** Active local `llama_ctx_size`, the gauge's maximum. */
    contextSize?: number | null;
    /** Reply length limit from Settings (`num_predict`). */
    outputTokenLimit?: number | null;
    /** Summarize earlier turns automatically near the context limit. */
    autoCompact?: boolean;
    /** Persisted chat history sidebar visibility preference. */
    sidebarOpen?: boolean;
    onSidebarOpenChange?: (open: boolean) => void;
    /** Models served by the Public Pool: no local tools, disclosure banner. */
    publicPoolModels?: string[];
  }

  let {
    models,
    visionModels = [],
    initialModel = null,
    onCopy,
    onClose,
    onOpenSettings,
    onOpenImageSettings,
    lumenToolsEnabled = false,
    lumenRefreshKey = 0,
    headerRight,
    historyVersion = 0,
    bare = false,
    consumerMode = false,
    torActive = false,
    contextSize = null,
    outputTokenLimit = null,
    autoCompact = true,
    sidebarOpen,
    onSidebarOpenChange,
    publicPoolModels = [],
  }: Props = $props();

  let selectedModel = $state("");
  let initializedModel = $state(false);
  let messages = $state<ChatMessage[]>([]);
  let draft = $state("");
  let lumenOpen = $state(false);
  let lumenStatus = $state<LumenStatus>({ configured: false, max_vram_gib: 8, cluster_enabled: false, distributed_ready: false, models: [] });
  let lumenModel = $state("");
  let lumenSize = $state("1024x1024");
  let lumenSeed = $state("");
  let lumenExecution = $state<"auto" | "local" | "distributed">("auto");
  let lumenReference = $state<string | null>(null);
  let imageCommand = $derived(/^\/image(?:\s|$)/i.test(draft.trim()));
  let lumenCanEdit = $derived(lumenStatus.models.some((model) => model.alias === lumenModel && model.profile === "flux3-klein"));
  let lumenReady = $derived(lumenStatus.configured && lumenStatus.models.some((m) => m.alias === lumenModel));
  function applyLumenStatus(status: LumenStatus) {
    lumenStatus = status;
    if (!status.models.some((m) => m.alias === lumenModel)) lumenModel = status.models[0]?.alias ?? "";
  }
  async function refreshLumen() {
    if (effectiveTorLocked) return;
    try { applyLumenStatus(await lumenApi.status()); } catch (e) { error = String(e); }
  }
  function closeLumen() {
    lumenOpen = false;
    lumenReference = null;
    if (/^\/image\s*$/i.test(draft.trim())) draft = "";
  }
  function openLumen() {
    if (lumenOpen || imageCommand) {
      closeLumen();
      return;
    }
    lumenOpen = true;
    void refreshLumen();
    if (!draft.trim()) draft = "/image ";
    requestAnimationFrame(() => textareaEl?.focus());
  }
  $effect(() => {
    if (lumenRefreshKey > 0 && !effectiveTorLocked) {
      void refreshLumen();
      void refreshCapabilities(true);
    }
  });
  function imageToolDefinition() {
    const mesh = imageBackend() === "mesh";
    return {
      name: IMAGE_TOOL_NAME, display_name: "Generate image", source: mesh ? `${MESH_TOOL_SOURCE} · Image` : "LUMEN · Engine", safe_auto_approve: false,
      definition: { type: "function", function: {
        name: IMAGE_TOOL_NAME,
        description: mesh
          ? "Generate one image on this device or the user's Trusted Circle. The verified image is shown to the user inline; returns its metadata, not image bytes."
          : "Generate one image through the LUCID engine using the user's selected image model. Returns verified image metadata, not image bytes.",
        parameters: { type: "object", properties: {
          prompt: { type: "string", maxLength: IMAGE_PROMPT_MAX_BYTES, description: "Detailed visual description" },
          width: { type: "integer", minimum: 64, maximum: 1024, multipleOf: 64, description: "Set together with height, or omit both" },
          height: { type: "integer", minimum: 64, maximum: 1024, multipleOf: 64, description: "Set together with width, or omit both" },
          seed: { type: "integer", minimum: 0, maximum: IMAGE_SEED_MAX },
        }, required: ["prompt"], additionalProperties: false }
      } }
    };
  }
  // Capability mesh: sub-jobs a private chat routes to this device, the
  // Trusted Circle, or (only with per-call consent) the Public Pool.
  const MAX_ARTIFACTS_PER_TURN = 4;
  const CATALOG_MAX_AGE_MS = 15_000;
  let capabilityCatalog = $state<CapabilityCatalog>(EMPTY_CAPABILITY_CATALOG);
  let capabilityCatalogAt = 0;
  let capabilityRefresh: Promise<void> | null = null;
  function refreshCapabilities(force = false): Promise<void> {
    if (effectiveTorLocked) {
      capabilityCatalog = EMPTY_CAPABILITY_CATALOG;
      return Promise.resolve();
    }
    if (capabilityRefresh) return capabilityRefresh;
    if (!force && Date.now() - capabilityCatalogAt < CATALOG_MAX_AGE_MS) return Promise.resolve();
    capabilityRefresh = capabilityApi
      .list()
      .then((catalog) => {
        if (!destroyed) capabilityCatalog = catalog;
      })
      .catch(() => {
        // No catalog (older engine, Tor, or offline) means no mesh tools.
        if (!destroyed) capabilityCatalog = EMPTY_CAPABILITY_CATALOG;
      })
      .finally(() => {
        capabilityCatalogAt = Date.now();
        capabilityRefresh = null;
      });
    return capabilityRefresh;
  }
  /** Local Only governs every capability call as well as the chat itself. */
  function chatLocalOnly(): boolean {
    return consumerMode ? false : localOnly;
  }
  function imageBackend(): "mesh" | "lumen" | null {
    return chooseImageBackend(capabilityCatalog, { lumenReady, localOnly: chatLocalOnly() });
  }
  /** "Allow Chat to Generate Images" governs the image tool on every backend. */
  function imageToolAvailable(): boolean {
    return lumenToolsEnabled && !effectiveTorLocked && imageBackend() !== null;
  }
  /** The turn about to be sent: its images, and its files with their refs. */
  interface PendingInputs {
    images?: string[];
    files?: ChatFileAttachment[];
  }
  /**
   * Attachments and earlier artifacts in this chat a capability may read, in
   * a stable order: `image-N`, `audio-N`, `pdf-N` and `artifact-N` refs.
   * `live` is the turn still running; stopped and failed turns offer nothing.
   */
  function capabilityInputs(pending: PendingInputs = {}, live: ChatMessage[] = []): CapabilityInputRef[] {
    return collectCapabilityInputs(messages, pending, live);
  }
  /** Pending files with the refs they will be sent with. */
  function pendingFilesWithRefs(): ChatFileAttachment[] {
    return assignChatFileRefs(messages, pendingFiles).map(({ id: _id, ...file }) => file);
  }
  /** What a message with only files asks for. */
  function defaultFilePrompt(files: ChatFileAttachment[]): string {
    const kinds = new Set(files.map((file) => chatFileKind(file.mime)));
    if (kinds.size > 1) return "Review the attached files.";
    return kinds.has("pdf") ? "Read the attached document." : "Transcribe the attached audio.";
  }
  function fileSummary(file: { name: string; mime: string; byte_len: number }): string {
    return `${file.name} · ${chatFileKind(file.mime) === "pdf" ? "PDF" : "WAV audio"} · ${formatBytes(file.byte_len)}`;
  }
  function nextArtifactRef(): string {
    const count = messages.reduce((sum, m) => sum + (m.capabilityArtifacts?.length ?? 0), 0);
    return `artifact-${count + 1}`;
  }

  interface PendingSpillover {
    capabilityId: string;
    providerCount: number;
    args: RenderedEntry[];
    inputLabel: string | null;
    resolve: (allow: boolean) => void;
  }
  let pendingSpillover = $state<PendingSpillover | null>(null);
  /** The inline Public Pool approval card; resolves false on Deny or Stop. */
  function requestPublicSpillover(
    offer: { capability_id: string; provider_count: number },
    args: unknown,
    input: CapabilityInputRef | null,
  ): Promise<boolean> {
    pendingSpillover?.resolve(false);
    return new Promise((resolve) => {
      pendingSpillover = {
        capabilityId: offer.capability_id,
        providerCount: offer.provider_count,
        args: formatToolArguments(args),
        inputLabel: input ? `${input.ref} (${input.label})` : null,
        resolve: (allow) => {
          pendingSpillover = null;
          resolve(allow);
        },
      };
    });
  }

  interface MeshExecution {
    ok: boolean;
    denied?: boolean;
    source: string;
    output: string;
  }
  async function runMeshCapability(
    call: ParsedCapabilityCall,
    displayArgs: unknown,
    assistant: ChatMessage,
    signal: AbortSignal,
  ): Promise<MeshExecution> {
    if ((assistant.capabilityArtifacts?.length ?? 0) >= MAX_ARTIFACTS_PER_TURN) {
      throw new Error(`At most ${MAX_ARTIFACTS_PER_TURN} artifacts per reply.`);
    }
    const label = capabilityLabel(call.capability_id);
    assistant.statusMessage = `Running ${label}…`;
    /** Set when MCP context ruled out Public Pool spillover without asking. */
    let mcpKeptPrivate = false;
    try {
      const result = await runCapabilityWithConsent(
        {
          capability_id: call.capability_id,
          params: call.params,
          input_mime: call.input?.mime ?? null,
          input_base64: call.input?.base64 ?? null,
          local_only: chatLocalOnly(),
        },
        (offer) => {
          assistant.statusMessage = null;
          // MCP data never reaches the Public Pool, not even copied into a
          // capability's arguments.
          if (mcpPrivate) {
            mcpKeptPrivate = true;
            return Promise.resolve(false);
          }
          return requestPublicSpillover(offer, displayArgs, call.input);
        },
        (request) => {
          assistant.statusMessage = request.allow_public_pool ? `Running ${label} on the Public Pool…` : `Running ${label}…`;
          return capabilityApi.invokeOnce(request, signal);
        },
      );
      if (signal.aborted || destroyed) throw new Error("Capability request cancelled");
      if (result.status === "declined") {
        return {
          ok: false,
          denied: true,
          source: MESH_TOOL_SOURCE,
          output: mcpKeptPrivate
            ? `${label} is only offered on the Public Pool, and this chat has MCP resources or prompts, which never go there. No device on this computer or in the Trusted Circle offers it.`
            : `The user declined running ${label} on the Public Pool. No device on this computer or in the Trusted Circle offers it.`,
        };
      }
      const ref = nextArtifactRef();
      assistant.capabilityArtifacts = [...(assistant.capabilityArtifacts ?? []), { artifact: result.artifact, ref }];
      return {
        ok: true,
        source: `${MESH_TOOL_SOURCE} · ${capabilityRouteLabel(result.artifact.route)} · ${capabilityVerificationLabel(result.artifact.verification)}`,
        output: capabilityToolResult(result.artifact, ref),
      };
    } finally {
      assistant.statusMessage = null;
    }
  }

  function toggleMeshPopover() {
    meshPopoverOpen = !meshPopoverOpen;
    if (meshPopoverOpen) void refreshCapabilities();
  }
  async function refreshMesh() {
    meshRefreshing = true;
    try {
      await refreshCapabilities(true);
    } finally {
      meshRefreshing = false;
    }
  }

  async function saveCapabilityArtifact(artifact: CapabilityArtifact) {
    try {
      await capabilityApi.save(artifact);
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    }
  }

  async function runImage(prompt: string, signal: AbortSignal, assistant: ChatMessage, options?: { width?: number; height?: number; seed?: number; reference?: string | null }) {
    if (!lumenReady || effectiveTorLocked) throw new Error("LUMEN needs a configured local image model; unavailable in Tor mode.");
    if ((assistant.generatedImages?.length ?? 0) >= 1) throw new Error("Only one image per chat turn is supported.");
    const [width, height] = lumenSize.split("x").map(Number);
    const seed = options?.seed ?? (lumenSeed.trim() ? Number(lumenSeed) : crypto.getRandomValues(new Uint32Array(1))[0]!);
    if (!Number.isSafeInteger(seed) || seed < 0 || seed > 4294967295) throw new Error("Seed must be a whole number between 0 and 4294967295.");
    assistant.statusMessage = "Preparing image model…";
    try {
      const image = await generateImage({
        model: lumenModel, prompt, width: options?.width ?? width!, height: options?.height ?? height!, seed,
        reference_data_url: options?.reference ?? undefined,
        execution: localOnly ? "local" : lumenExecution,
      }, signal, (progress) => {
        const percent = typeof progress.fraction === "number" ? ` · ${Math.round(progress.fraction * 100)}%` : "";
        assistant.statusMessage = (progress.message ?? "Generating image") + percent;
      });
      if (signal.aborted || destroyed) throw new Error("Image generation cancelled");
      assistant.generatedImages = [...(assistant.generatedImages ?? []), { ...image, prompt }];
      return image;
    } finally {
      assistant.statusMessage = null;
    }
  }
  async function sendImage(prompt: string) {
    if (busy || mcpInProgress || mcpLoading !== null || pendingMcpContext.length || !prompt || effectiveTorLocked || !lumenReady) return;
    const attachmentProblem = imageCommandAttachmentProblem({ images: pendingImages.length, files: pendingFiles.length });
    if (attachmentProblem) { error = attachmentProblem; return; }
    const request = beginTurn();
    error = null; followReply = true;
    const turn = messages.length;
    messages.push({ role: "user", content: draft.trim(), inHistory: false }, {
      role: "assistant", content: "", inHistory: false, status: "streaming",
    });
    const assistant = messages[turn + 1]!;
    draft = "";
    try {
      await runImage(prompt, request.signal, assistant, { reference: lumenReference });
      lumenReference = null;
      assistant.status = "complete";
    } catch (e) {
      assistant.status = request.signal.aborted ? "stopped" : "interrupted";
      if (!request.signal.aborted && !destroyed) error = String(e);
    } finally {
      activeRequest = undefined;
      busy = false; stopping = false;
    }
  }
  let localOnly = $state(false);
  let lumenDistributedUnsupported = $derived(
    !localOnly &&
      lumenReady &&
      (lumenExecution === "distributed" || (lumenExecution === "auto" && lumenStatus.cluster_enabled)) &&
      lumenStatus.models.find((m) => m.alias === lumenModel)?.profile !== "qwen-image-2.1-turbo"
  );
  let busy = $state(false);
  let stopping = $state(false);
  let error = $state<string | null>(null);
  let messageList: HTMLDivElement | undefined = $state(undefined);
  let textareaEl: HTMLTextAreaElement | undefined = $state(undefined);
  let searchInputEl: HTMLInputElement | undefined = $state(undefined);
  let composerExpanded = $state(false);
  let showJumpToBottom = $state(false);
  let expandedEvidenceIndex = $state<number | null>(null);
  let copiedMessageIndex = $state<number | null>(null);
  let copiedTimer: ReturnType<typeof setTimeout> | null = null;
  let copiedProvenanceIndex = $state<number | null>(null);
  let provenanceCopiedTimer: ReturnType<typeof setTimeout> | null = null;
  let followReply = true;
  let activeRequest: AbortController | undefined;
  let destroyed = false;
  let telemetry = $state<TelemetryPayload | null>(null);
  let activatingModel = $state<string | null>(null);
  let cancellingActivation = $state(false);
  let telemetryPollTimer: ReturnType<typeof setTimeout> | null = null;
  let activationSeq = 0;
  let activationTimer: ReturnType<typeof setTimeout> | null = null;

  // Context management: the rules live in contextManager.ts.
  const COMPACT_COMMAND = /^\/compact$/i;
  const CONTINUE_PROMPT =
    "Your previous reply was cut off by the output length limit. Continue exactly where it stopped, without repeating or summarizing what you already wrote.";
  /** Measured / estimated prompt tokens for the selected model's tokenizer. */
  let contextCalibration = $state<{ model: string; factor: number } | null>(null);
  /** The prompt size the backend measured for this chat's latest request. */
  let lastMeasuredPrompt = $state<{ threadId: string; tokens: number } | null>(null);
  let compacting = $state(false);
  const agencyCatalog = getAgencyCatalog();
  let activeAgent = $state<AgencyAgent | null>(null);
  let agentMenuOpen = $state(false);
  let agentMenuQuery = $state("");
  let agentTokenSpan = $state<DollarToken | null>(null);
  let agentMenuIndex = $state(0);
  let agentMenuItems = $derived(agentMenuOpen ? rankAgencyAgents(agentMenuQuery) : []);
  let contextNotice = $state<string | null>(null);
  let openSummaryIndex = $state<number | null>(null);

  // Opt-in local searchable history & folders state
  let historyOpen = $state(true);
  $effect(() => {
    if (sidebarOpen !== undefined) {
      historyOpen = sidebarOpen;
    }
  });
  function setHistoryOpen(open: boolean) {
    historyOpen = open;
    if (open) void refreshHistory();
    onSidebarOpenChange?.(open);
  }
  let showSidebarMenu = $state(false);
  let sidebarMenuEl: HTMLDivElement | undefined = $state(undefined);
  // The Mesh pill's popover: live capabilities by route.
  let meshPopoverOpen = $state(false);
  let meshRefreshing = $state(false);
  let meshMenuEl: HTMLDivElement | undefined = $state(undefined);
  let historyConfig = $state<ChatHistoryConfig>({
    enabled: false,
    tor_locked: false,
    thread_count: 0,
  });
  let threads = $state<ChatThreadSummary[]>([]);
  let folders = $state<string[]>([]);
  let selectedFolder = $state<string>("__all__");
  let searchQuery = $state("");
  let searchTimer: ReturnType<typeof setTimeout> | null = null;
  let currentThreadId = $state<string>(newUuid());
  let currentThreadMcpPrivate = $state(false);
  let currentThreadTitle = $state<string>("");
  let currentThreadFolder = $state<string | null>(null);
  let currentThreadPinned = $state<boolean>(false);
  let currentThreadCreatedAt = $state<number>(0);
  let renamingThreadId = $state<string | null>(null);
  let renameDraft = $state<string>("");
  let creatingFolder = $state(false);
  let newFolderDraft = $state("");
  let renamingFolder = $state<string | null>(null);
  let renameFolderDraft = $state("");
  let draggedThreadId = $state<string | null>(null);
  let dragOverFolder = $state<string | null>(null);
  let collapsedGroups = $state<Record<string, boolean>>({});
  let openThreadMenu = $state<{
    thread: ChatThreadSummary;
    top: number;
    left: number;
    showFolders: boolean;
  } | null>(null);
  let threadMenuEl: HTMLDivElement | undefined = $state(undefined);
  let chatInfoThread = $state<StoredChatThread | null>(null);
  let chatInfoLoading = $state(false);
  let chatInfoError = $state<string | null>(null);
  let lastAppliedInitialModel = $state<string | null>(null);

  // GUI Tools, Skills & MCP Hub state
  let toolsHub = $state<ToolsHubSnapshot | null>(null);
  let showToolsModal = $state(false);
  let toolsModalTab = $state<"prompt" | "builtins" | "skills" | "mcp">("builtins");
  let expandedToolOutputs = $state<Record<string, boolean>>({});
  let pendingApproval = $state<PendingApproval | null>(null);
  let pendingMcp = $state<{
    source: string;
    round: number;
    forms: McpForm[];
    requestsRoots: boolean;
    error?: string;
    resolve: (answer: McpResponses | null) => void;
  } | null>(null);
  let mcpInProgress = $state(false);
  let threadSwitchBlocked = $derived(busy && (!mcpInProgress || stopping));
  let afterMcpStop: (() => void) | undefined;
  let confirmingAlways = $state(false);
  let sessionApprovedTools = $state<Set<string>>(new Set());
  /** Tools the model loaded with `tool_search`; they stay offered in that chat. */
  let searchedTools = $state<{ threadId: string; names: ReadonlySet<string> } | null>(null);

  const hasCustomSystemPrompt = $derived(
    Boolean((toolsHub?.state.system_prompt ?? "").trim()),
  );

  function openToolsModal(initialTab: "prompt" | "builtins" | "skills" | "mcp" = "builtins") {
    toolsModalTab = initialTab;
    void refreshToolsHub();
    void refreshLumen();
    showToolsModal = true;
  }

  function primaryToolHint(act: ToolCallActivity): string | null {
    const entries = formatToolArguments(act.arguments);
    if (entries.length === 0) return null;
    const preferred =
      entries.find((e) => /^(query|q|url|path|expression|command|prompt|symbol|topic)$/i.test(e.key)) ??
      entries[0];
    if (!preferred?.value) return null;
    const compact = preferred.value.replace(/\s+/g, " ").trim();
    return compact.length > 52 ? `${compact.slice(0, 49)}…` : compact;
  }

  function summarizeToolRollup(activities: ToolCallActivity[]): {
    label: string;
    detail: string | null;
    state: "running" | "error" | "done";
  } {
    const running = activities.filter((a) => a.status === "running" || a.status === "pending");
    const hasError = activities.some((a) => a.status === "error" || a.status === "denied");
    if (running.length > 0) {
      const current = running[running.length - 1]!;
      const progress = activities.length > 1 ? ` (${activities.length - running.length + 1}/${activities.length})` : "";
      return {
        label: `Running ${current.name}${progress}…`,
        detail: primaryToolHint(current),
        state: "running",
      };
    }
    if (activities.length === 1) {
      const only = activities[0]!;
      const verb = only.status === "denied" ? "Declined" : only.status === "error" ? "Failed" : "Used";
      return {
        label: `${verb} ${only.name}`,
        detail: primaryToolHint(only),
        state: hasError ? "error" : "done",
      };
    }
    const uniqueNames = Array.from(new Set(activities.map((a) => a.name)));
    const summaryNames =
      uniqueNames.length <= 3
        ? uniqueNames.join(", ")
        : `${uniqueNames.slice(0, 2).join(", ")} +${uniqueNames.length - 2}`;
    return {
      label: `Used ${activities.length} tools`,
      detail: summaryNames,
      state: hasError ? "error" : "done",
    };
  }

  // Multimodal image attachment state
  let pendingImages = $state<PendingImage[]>([]);
  // WAV and PDF files for capability tools (transcription, OCR).
  let pendingFiles = $state<PendingFile[]>([]);
  /** MCP resources and prompts waiting in the composer (text in memory only). */
  let pendingMcpContext = $state<McpContextAttachment[]>([]);
  /** The MCP resources & prompts picker in the composer. */
  let mcpMenuOpen = $state(false);
  let mcpForm = $state<McpContextForm | null>(null);
  /** Label of the MCP resource or prompt being fetched, or null. */
  let mcpLoading = $state<string | null>(null);
  let slashMenuIndex = $state(0);
  /** The draft whose `/` menu Escape closed; typing reopens it. */
  let slashMenuDismissedFor = $state<string | null>(null);
  /** Files still being read; Send waits for them. */
  let readingAttachments = $state(0);
  const syncReadingAttachments = () => {
    readingAttachments = imageIntake.inFlight + fileIntake.inFlight;
  };
  // Each read holds its slot until it lands, and a read that finishes after
  // a thread switch is dropped instead of joining the new thread's composer.
  const imageIntake = new AttachmentIntake(syncReadingAttachments);
  const fileIntake = new AttachmentIntake(syncReadingAttachments);
  let isDragging = $state(false);
  let dragDepth = 0;
  let imageInputEl: HTMLInputElement;
  let lightboxImage = $state<string | null>(null);

  const visionSet = $derived(new Set(visionModels));
  const selectedSupportsVision = $derived(
    selectedModel ? visionSet.has(selectedModel) : false,
  );
  const firstVisionModel = $derived(
    models.find((m) => visionSet.has(m)) ?? null,
  );

  function readFileAsDataUrl(file: File): Promise<string> {
    return new Promise((resolve, reject) => {
      const reader = new FileReader();
      reader.onload = () => {
        if (typeof reader.result === "string") {
          resolve(reader.result);
        } else {
          reject(new Error("Could not read image file."));
        }
      };
      reader.onerror = () => reject(new Error("Could not read image file."));
      reader.readAsDataURL(file);
    });
  }

  function loadImageElement(dataUrl: string): Promise<HTMLImageElement> {
    return new Promise((resolve, reject) => {
      const img = new Image();
      img.onload = () => resolve(img);
      img.onerror = () => reject(new Error("Invalid or corrupted image file."));
      img.src = dataUrl;
    });
  }

  function inferImageMime(file: File): string {
    const raw = (file.type || "").toLowerCase().trim();
    if (raw) return raw === "image/jpg" ? "image/jpeg" : raw;
    const ext = file.name.toLowerCase().split(".").pop() ?? "";
    if (ext === "png") return "image/png";
    if (ext === "jpg" || ext === "jpeg") return "image/jpeg";
    if (ext === "webp") return "image/webp";
    if (ext === "gif") return "image/gif";
    return "";
  }

  function dataUrlMime(dataUrl: string): string {
    const match = dataUrl.match(/^data:([^;]+);base64,/i);
    const mime = match?.[1]?.toLowerCase() ?? "";
    return mime === "image/jpg" ? "image/jpeg" : mime;
  }

  function transcodeImageElement(
    img: HTMLImageElement,
    preferPng: boolean,
  ): { dataUrl: string; width: number; height: number } | null {
    const width = img.naturalWidth || img.width;
    const height = img.naturalHeight || img.height;

    if (preferPng) {
      const scale = Math.min(1, 1280 / Math.max(width, height, 1));
      const targetW = Math.max(1, Math.round(width * scale));
      const targetH = Math.max(1, Math.round(height * scale));
      const canvas = document.createElement("canvas");
      canvas.width = targetW;
      canvas.height = targetH;
      const ctx = canvas.getContext("2d");
      if (ctx) {
        ctx.drawImage(img, 0, 0, targetW, targetH);
        const pngUrl = canvas.toDataURL("image/png");
        if (pngUrl.length <= TARGET_MAX_IMAGE_CHARS) {
          return { dataUrl: pngUrl, width: targetW, height: targetH };
        }
      }
    }

    const attempts: Array<{ maxDim: number; quality: number }> = [
      { maxDim: 1280, quality: 0.84 },
      { maxDim: 1024, quality: 0.76 },
      { maxDim: 840, quality: 0.68 },
      { maxDim: 680, quality: 0.58 },
    ];

    let best: { dataUrl: string; width: number; height: number } | null = null;
    for (const attempt of attempts) {
      const scale = Math.min(1, attempt.maxDim / Math.max(width, height, 1));
      const targetW = Math.max(1, Math.round(width * scale));
      const targetH = Math.max(1, Math.round(height * scale));
      const canvas = document.createElement("canvas");
      canvas.width = targetW;
      canvas.height = targetH;
      const ctx = canvas.getContext("2d");
      if (!ctx) break;
      ctx.drawImage(img, 0, 0, targetW, targetH);
      const encoded = canvas.toDataURL("image/jpeg", attempt.quality);
      best = { dataUrl: encoded, width: targetW, height: targetH };
      if (encoded.length <= TARGET_MAX_IMAGE_CHARS) {
        break;
      }
    }
    return best;
  }

  async function normalizeWireImageDataUrl(dataUrl: string): Promise<string> {
    if (BACKEND_NATIVE_IMAGE_MIMES.has(dataUrlMime(dataUrl))) {
      return dataUrl;
    }
    const img = await loadImageElement(dataUrl);
    const converted = transcodeImageElement(img, true);
    if (!converted) {
      throw new Error("Could not convert image to PNG or JPEG.");
    }
    return converted.dataUrl;
  }

  async function prepareImageFile(file: File): Promise<PendingImage> {
    const mime = inferImageMime(file);
    if (!ALLOWED_IMAGE_MIMES.has(mime)) {
      throw new Error(
        fileAttachBlocked
          ? `Unsupported file “${sanitizeAttachmentName(file.name)}”. Allowed image types: PNG, JPEG, WebP, GIF.`
          : `Unsupported file “${sanitizeAttachmentName(file.name)}”. Attach a PNG, JPEG, WebP or GIF image, a WAV audio file, or a PDF.`,
      );
    }
    if (file.size > MAX_RAW_UPLOAD_BYTES) {
      throw new Error(`Image "${file.name || "screenshot"}" exceeds the 20 MB limit.`);
    }

    const rawDataUrl = await readFileAsDataUrl(file);
    const img = await loadImageElement(rawDataUrl);
    const width = img.naturalWidth || img.width;
    const height = img.naturalHeight || img.height;
    const effectiveMime = dataUrlMime(rawDataUrl) || mime;

    // Keep original bytes only when already backend-native (PNG/JPEG/GIF) and
    // within size bounds. WebP must be transcoded because llama-server's
    // stb_image decoder does not support WebP.
    if (
      BACKEND_NATIVE_IMAGE_MIMES.has(effectiveMime) &&
      rawDataUrl.length <= TARGET_MAX_IMAGE_CHARS &&
      Math.max(width, height) <= 1280
    ) {
      return {
        id: newUuid(),
        name: file.name || "screenshot.png",
        dataUrl: rawDataUrl,
        width,
        height,
        kb: Math.max(1, Math.round((rawDataUrl.length * 0.75) / 1024)),
      };
    }

    const converted = transcodeImageElement(
      img,
      effectiveMime === "image/webp" || effectiveMime === "image/png",
    );
    if (!converted) {
      throw new Error(`Could not process image "${file.name || "screenshot"}".`);
    }

    const fallbackExt = dataUrlMime(converted.dataUrl) === "image/png" ? "png" : "jpg";
    return {
      id: newUuid(),
      name: file.name || `screenshot.${fallbackExt}`,
      dataUrl: converted.dataUrl,
      width: converted.width,
      height: converted.height,
      kb: Math.max(1, Math.round((converted.dataUrl.length * 0.75) / 1024)),
    };
  }

  /** Why the composer takes no files right now (a reply is running), or null. */
  function composerBlocked(): string | null {
    if (destroyed) return "This chat was closed.";
    return busy ? "Wait for the reply to finish before attaching files." : null;
  }

  async function attachImageFiles(files: File[]) {
    if (files.length === 0 || busy) return;
    const message = await imageIntake.attach(files, {
      limit: MAX_PENDING_IMAGES,
      pendingCount: () => pendingImages.length,
      blocked: composerBlocked,
      read: prepareImageFile,
      accept: (image) => {
        pendingImages = [...pendingImages, image];
      },
      fullMessage: `At most ${MAX_PENDING_IMAGES} images can be attached to one message.`,
      partialMessage: (count) => `Attached the first ${count} images (limit ${MAX_PENDING_IMAGES} per message).`,
    });
    if (message && !destroyed) error = message;
  }

  function removePendingImage(id: string) {
    pendingImages = pendingImages.filter((img) => img.id !== id);
  }

  /** Reads one WAV or PDF and checks size and magic bytes before it is held. */
  async function prepareChatFile(file: File): Promise<PendingFile> {
    const problem = chatFileProblem(file);
    if (problem) throw new Error(problem);
    const bytes = new Uint8Array(await file.arrayBuffer());
    const check = validateChatFile(file, bytes);
    if (!check.ok) throw new Error(check.error);
    return { id: newUuid(), name: check.name, mime: check.mime, byte_len: check.byte_len, base64: encodeBase64(bytes) };
  }

  async function attachChatFiles(files: File[]) {
    if (files.length === 0 || busy) return;
    const message = await fileIntake.attach(files, {
      limit: MAX_PENDING_FILES,
      pendingCount: () => pendingFiles.length,
      // Fails closed in Tor mode and in Public Pool chats, checked again once each file is read.
      blocked: () => fileAttachBlocked ?? composerBlocked(),
      read: prepareChatFile,
      accept: (file) => {
        pendingFiles = [...pendingFiles, file];
      },
      fullMessage: `At most ${MAX_PENDING_FILES} audio or PDF files can be attached to one message.`,
      partialMessage: (count) => `Attached the first ${count} files (limit ${MAX_PENDING_FILES} audio or PDF files per message).`,
      budget: {
        size: (file) => file.size,
        held: () => heldChatFileBytes(messages, pendingFiles),
        // The per-file limits read better than the chat-wide one, so they come first.
        problem: (file, held) => chatFileProblem(file) ?? chatFileBudgetProblem(file, held),
      },
    });
    if (message && !destroyed) error = message;
  }

  function removePendingFile(id: string) {
    pendingFiles = pendingFiles.filter((file) => file.id !== id);
  }

  /** Routes picked, dropped or pasted files: WAV and PDF to capability tools, the rest to images. */
  async function attachFiles(files: File[]) {
    if (files.length === 0 || busy) return;
    error = null;
    const documents = files.filter((file) => chatFileMime(file.name, file.type) !== null);
    await attachImageFiles(files.filter((file) => !documents.includes(file)));
    await attachChatFiles(documents);
  }

  function handleDragEnter(event: DragEvent) {
    if (!event.dataTransfer?.types?.includes("Files")) return;
    event.preventDefault();
    dragDepth += 1;
    isDragging = true;
  }

  function handleDragOver(event: DragEvent) {
    if (!event.dataTransfer?.types?.includes("Files")) return;
    event.preventDefault();
    if (event.dataTransfer) {
      event.dataTransfer.dropEffect = "copy";
    }
  }

  function handleDragLeave(event: DragEvent) {
    if (!event.dataTransfer?.types?.includes("Files")) return;
    event.preventDefault();
    dragDepth = Math.max(0, dragDepth - 1);
    if (dragDepth === 0) {
      isDragging = false;
    }
  }

  function handleDrop(event: DragEvent) {
    event.preventDefault();
    dragDepth = 0;
    isDragging = false;
    const files = Array.from(event.dataTransfer?.files ?? []);
    if (files.length > 0) {
      void attachFiles(files);
    }
  }

  function handlePaste(event: ClipboardEvent) {
    const items = Array.from(event.clipboardData?.items ?? []);
    const pasted: File[] = [];
    for (const item of items) {
      if (item.kind === "file" && (item.type.startsWith("image/") || chatFileMime("", item.type) !== null)) {
        const file = item.getAsFile();
        if (file) pasted.push(file);
      }
    }
    if (pasted.length > 0) {
      event.preventDefault();
      void attachFiles(pasted);
    }
  }

  function handleFileInputChange(event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const files = Array.from(input.files ?? []);
    input.value = "";
    if (files.length > 0) {
      void attachFiles(files);
    }
  }

  function formatGpuBackend(backend: string | null | undefined): string {
    if (!backend) return "GPU";
    switch (backend.toLowerCase()) {
      case "metal":
        return "Metal";
      case "cuda":
        return "CUDA";
      case "vulkan":
        return "Vulkan";
      case "rocm":
        return "ROCm";
      case "cpu":
        return "CPU";
      default:
        return backend.toUpperCase();
    }
  }

  function buildShardSummary(data: TelemetryPayload | null): string | null {
    if (!data || !data.cluster.cluster_enabled) return null;
    const quorum = data.quorum ?? data.cluster.quorum ?? null;
    if (quorum && quorum.state === "waiting") return null;
    const activeHelpers = data.cluster.helpers.filter(
      (h) => (h.slices ?? 0) > 0 || h.active_tunnels > 0,
    );
    if (activeHelpers.length === 0) return null;
    const localBackend = formatGpuBackend(data.cluster.local_backend);
    const localPart =
      typeof data.cluster.local_layers === "number" && data.cluster.local_layers > 0
        ? `${localBackend} ${data.cluster.local_layers}L`
        : typeof data.cluster.local_slices === "number" && data.cluster.local_slices > 0
          ? `${localBackend} (${data.cluster.local_slices}s)`
          : localBackend;
    const helperParts = activeHelpers.map((h) => {
      const b = h.backend ? ` ${formatGpuBackend(h.backend)}` : "";
      if (typeof h.layers === "number" && h.layers > 0) {
        return `${h.label}${b} ${h.layers}L`;
      }
      if (typeof h.slices === "number" && h.slices > 0) {
        return `${h.label}${b} (${h.slices}s)`;
      }
      return `${h.label}${b}`;
    });
    const gpuCount = activeHelpers.length + 1;
    return `${gpuCount}-GPU Sharded · ${[localPart, ...helperParts].join(" + ")}`;
  }

  function sumOptional(a: number | null | undefined, b: number | null | undefined): number | null {
    if (a == null && b == null) return null;
    return (a ?? 0) + (b ?? 0);
  }

  async function refreshTelemetry() {
    try {
      const next = await lucidApi.getTelemetry();
      if (!destroyed) telemetry = next;
    } catch {
      // Telemetry is advisory metadata; never block chat.
    }
  }

  function scheduleModelActivation(model: string, immediate = false) {
    if (!model || busy || destroyed) return;
    if (activationTimer) {
      clearTimeout(activationTimer);
      activationTimer = null;
    }
    const seq = ++activationSeq;
    const run = async () => {
      if (destroyed || seq !== activationSeq) return;
      activatingModel = model;
      error = null;
      scheduleTelemetryPoll();
      try {
        await lucidApi.activateChatModel(model, localOnly, true);
        if (destroyed || seq !== activationSeq) return;
        await refreshTelemetry();
      } catch (err) {
        if (destroyed || seq !== activationSeq) return;
        error = err instanceof Error ? err.message : String(err);
      } finally {
        if (!destroyed && seq === activationSeq) {
          activatingModel = null;
        }
      }
    };
    if (immediate) {
      void run();
    } else {
      activationTimer = setTimeout(() => {
        activationTimer = null;
        void run();
      }, 250);
    }
  }

  async function cancelActivation() {
    if (cancellingActivation) return;
    cancellingActivation = true;
    activationSeq += 1;
    try {
      await lucidApi.cancelModelActivation();
    } catch {
      // Best-effort cancel.
    } finally {
      activatingModel = null;
      cancellingActivation = false;
      await refreshTelemetry();
    }
  }

  function selectAndActivateModel(model: string) {
    if (!model) return;
    selectedModel = model;
    scheduleModelActivation(model, true);
  }

  async function refreshHistory() {
    try {
      const cfg = await chatHistoryApi.getConfig();
      if (destroyed) return;
      historyConfig = cfg;
      if (!cfg.tor_locked) {
        const [nextThreads, nextFolders] = await Promise.all([
          chatHistoryApi.listThreads(searchQuery),
          chatHistoryApi.listFolders(),
        ]);
        if (destroyed) return;
        threads = nextThreads;
        folders = nextFolders;
        if (
          selectedFolder !== "__all__" &&
          selectedFolder !== "__unfiled__" &&
          !folders.includes(selectedFolder)
        ) {
          selectedFolder = "__all__";
        }
      } else {
        threads = [];
        folders = [];
      }
    } catch {
      // History is optional; never block chat.
    }
  }

  const filteredThreads = $derived.by(() => {
    if (selectedFolder === "__all__") return threads;
    if (selectedFolder === "__unfiled__") {
      return threads.filter((t) => !t.folder);
    }
    return threads.filter((t) => t.folder === selectedFolder);
  });

  const groupedThreads = $derived.by(() => {
    const pinned: ChatThreadSummary[] = [];
    const recents: ChatThreadSummary[] = [];

    for (const thread of filteredThreads) {
      if (thread.pinned) {
        pinned.push(thread);
      } else {
        recents.push(thread);
      }
    }

    const groups: Array<{ id: string; label: string; items: ChatThreadSummary[] }> = [];
    if (pinned.length > 0) groups.push({ id: "pinned", label: "Pinned", items: pinned });
    if (recents.length > 0) groups.push({ id: "recents", label: "Recents", items: recents });
    return groups;
  });

  function toggleGroupCollapsed(groupId: string) {
    collapsedGroups = {
      ...collapsedGroups,
      [groupId]: !collapsedGroups[groupId],
    };
  }

  function openThreadContextMenu(event: MouseEvent, thread: ChatThreadSummary) {
    event.stopPropagation();
    if (openThreadMenu?.thread.id === thread.id) {
      openThreadMenu = null;
      return;
    }
    const rect = (event.currentTarget as HTMLElement).getBoundingClientRect();
    const menuWidth = 224;
    const menuEstHeight = 250;
    const left = Math.min(
      Math.max(8, rect.right - 12),
      Math.max(8, window.innerWidth - menuWidth - 12),
    );
    const top = Math.min(
      Math.max(8, rect.bottom + 4),
      Math.max(8, window.innerHeight - menuEstHeight - 12),
    );
    openThreadMenu = {
      thread,
      top,
      left,
      showFolders: false,
    };
  }

  function buildInMemoryThreadSnapshot(): StoredChatThread {
    const storedMessages: StoredChatMessage[] = messages.map((m) => ({
      role: m.role,
      content: m.content,
      images: m.images && m.images.length > 0 ? m.images : undefined,
      attachments: storeChatFiles(m.files),
      mcp_context: storeMcpContext(m.mcpContext),
      in_history: m.inHistory,
      evidence: m.evidence ? storeEvidence(m.evidence) : null,
      shard_summary: m.shardSummary ?? null,
      tool_calls: (m.toolActivities ?? []).map((t) => ({
        id: t.id,
        name: t.name,
        arguments: t.arguments,
        source: t.source,
        status: t.status,
        output: t.output ?? null,
      })),
      tools_offered: m.toolsOffered ?? null,
      model: m.model ?? (m.role === "assistant" ? selectedModel || null : null),
      prompt_tokens: m.usage?.prompt_tokens ?? null,
      completion_tokens: m.usage?.completion_tokens ?? null,
      eval_duration_ms: m.usage?.eval_duration_ms ?? null,
      total_duration_ms: m.usage?.total_duration_ms ?? null,
      commitment: m.usage?.commitment ?? null,
      kind: m.kind ?? null,
      truncated: Boolean(m.truncated),
    }));
    const now = Date.now();
    return {
      id: currentThreadId,
      mcp_private: mcpPrivate,
      title: currentThreadTitle || messages.find((m) => m.role === "user")?.content.slice(0, 60) || "Current Chat",
      model: selectedModel || "unknown",
      folder: currentThreadFolder,
      pinned: currentThreadPinned,
      created_at_ms: currentThreadCreatedAt || now,
      updated_at_ms: now,
      messages: storedMessages,
    };
  }

  async function openThreadInfoModal(thread?: ChatThreadSummary) {
    openThreadMenu = null;
    chatInfoError = null;
    if (!thread || (thread.id === currentThreadId && messages.length > 0)) {
      chatInfoThread = buildInMemoryThreadSnapshot();
      chatInfoLoading = false;
      return;
    }
    chatInfoLoading = true;
    chatInfoThread = null;
    try {
      const loaded = await chatHistoryApi.loadThread(thread.id);
      if (!destroyed) {
        chatInfoThread = loaded;
      }
    } catch (err) {
      if (!destroyed) {
        chatInfoError = err instanceof Error ? err.message : String(err);
      }
    } finally {
      if (!destroyed) {
        chatInfoLoading = false;
      }
    }
  }

  function formatDurationMs(ms: number): string {
    if (!ms || ms <= 0) return "—";
    if (ms < 1000) return `${Math.round(ms)} ms`;
    const secs = ms / 1000;
    if (secs < 60) return `${secs.toFixed(secs >= 10 ? 1 : 2)}s`;
    const mins = Math.floor(secs / 60);
    const rem = Math.round(secs % 60);
    return `${mins}m ${rem}s`;
  }

  function formatExactDateTime(ms: number): string {
    if (!ms || ms <= 0) return "Just now";
    try {
      return new Intl.DateTimeFormat("en-US", {
        month: "short",
        day: "numeric",
        year: "numeric",
        hour: "numeric",
        minute: "2-digit",
      }).format(new Date(ms));
    } catch {
      return "—";
    }
  }

  function formatRouteShort(stored: StoredChatMessage["evidence"]): string {
    const ev = restoreStoredEvidence(stored);
    if (!ev) return "Unknown Route";
    if (ev.route === "local") return routeLabel(ev.route);
    return `${routeLabel(ev.route)} · ${evidenceVerificationLabel(ev)}`;
  }

  interface ChatInfoModelStat {
    model: string;
    turns: number;
    promptTokens: number;
    completionTokens: number;
    evalDurationMs: number;
    totalDurationMs: number;
    routeLabel: string;
    shardSummary: string | null;
  }

  interface ChatInfoTurnRow {
    index: number;
    model: string;
    promptTokens: number | null;
    completionTokens: number | null;
    estimatedTokens: number;
    evalDurationMs: number | null;
    totalDurationMs: number | null;
    tokPerSec: number | null;
    images: number;
    toolCalls: number;
    routeLabel: string;
    receiptVerified: boolean | null;
    commitment: string | null;
    userPreview: string;
  }

  const chatInfoStats = $derived.by(() => {
    const thread = chatInfoThread;
    if (!thread) return null;

    const msgs = (thread.messages ?? []).filter((m) => m.kind !== "compaction");
    let userMessages = 0;
    let assistantMessages = 0;
    let totalChars = 0;
    let totalImages = 0;
    let totalImageBytes = 0;
    let totalToolCalls = 0;
    let exactPromptTokens = 0;
    let exactCompletionTokens = 0;
    let measuredTurns = 0;
    let totalEvalMs = 0;
    let totalDurationMs = 0;
    let verifiedReceipts = 0;
    let latestCommitment: string | null = null;
    let shardSummary: string | null = null;

    const modelMap = new Map<string, ChatInfoModelStat>();
    const turns: ChatInfoTurnRow[] = [];
    let pendingUserImages = 0;
    let pendingUserPreview = "";

    for (const msg of msgs) {
      const contentLen = (msg.content ?? "").length;
      totalChars += contentLen;
      const imgCount = msg.images?.length ?? 0;
      totalImages += imgCount;
      for (const img of msg.images ?? []) {
        totalImageBytes += Math.round(img.length * 0.75);
      }

      if (msg.role === "user") {
        userMessages += 1;
        pendingUserImages = imgCount;
        pendingUserPreview = (msg.content ?? "").trim().replace(/\s+/g, " ").slice(0, 72);
      } else if (msg.role === "assistant") {
        assistantMessages += 1;
        const toolCount = msg.tool_calls?.length ?? 0;
        totalToolCalls += toolCount;

        const modelName = msg.model || thread.model || "unknown";
        const pTok = typeof msg.prompt_tokens === "number" ? msg.prompt_tokens : null;
        const cTok = typeof msg.completion_tokens === "number" ? msg.completion_tokens : null;
        const eMs = typeof msg.eval_duration_ms === "number" ? msg.eval_duration_ms : null;
        const tMs = typeof msg.total_duration_ms === "number" ? msg.total_duration_ms : null;

        if (pTok !== null || cTok !== null) {
          measuredTurns += 1;
          exactPromptTokens += pTok ?? 0;
          exactCompletionTokens += cTok ?? 0;
        }
        if (eMs !== null) totalEvalMs += eMs;
        if (tMs !== null) totalDurationMs += tMs;
        if (msg.evidence?.receipt_verified) verifiedReceipts += 1;
        if (msg.commitment) latestCommitment = msg.commitment;
        if (msg.shard_summary) shardSummary = msg.shard_summary;

        const routeText = formatRouteShort(msg.evidence);
        const existing = modelMap.get(modelName) ?? {
          model: modelName,
          turns: 0,
          promptTokens: 0,
          completionTokens: 0,
          evalDurationMs: 0,
          totalDurationMs: 0,
          routeLabel: routeText,
          shardSummary: msg.shard_summary ?? null,
        };
        existing.turns += 1;
        existing.promptTokens += pTok ?? 0;
        existing.completionTokens += cTok ?? 0;
        existing.evalDurationMs += eMs ?? 0;
        existing.totalDurationMs += tMs ?? 0;
        existing.routeLabel = routeText;
        if (msg.shard_summary) existing.shardSummary = msg.shard_summary;
        modelMap.set(modelName, existing);

        const tokPerSec =
          cTok !== null && cTok > 0 && eMs !== null && eMs > 0
            ? cTok / (eMs / 1000)
            : null;

        turns.push({
          index: assistantMessages,
          model: modelName,
          promptTokens: pTok,
          completionTokens: cTok,
          estimatedTokens: estimateTokensFromChars(contentLen),
          evalDurationMs: eMs,
          totalDurationMs: tMs,
          tokPerSec,
          images: pendingUserImages,
          toolCalls: toolCount,
          routeLabel: routeText,
          receiptVerified: msg.evidence?.receipt_verified ?? null,
          commitment: msg.commitment ?? null,
          userPreview: pendingUserPreview,
        });
        pendingUserImages = 0;
        pendingUserPreview = "";
      }
    }

    const approxPayloadBytes =
      totalChars + totalImageBytes + msgs.length * 180;
    const avgTokPerSec =
      exactCompletionTokens > 0 && totalEvalMs > 0
        ? exactCompletionTokens / (totalEvalMs / 1000)
        : null;
    const estimatedTotalTokens = estimateTokensFromChars(totalChars);

    return {
      thread,
      totalMessages: msgs.length,
      userMessages,
      assistantMessages,
      totalChars,
      totalImages,
      totalImageBytes,
      totalToolCalls,
      exactPromptTokens,
      exactCompletionTokens,
      exactTotalTokens: exactPromptTokens + exactCompletionTokens,
      estimatedTotalTokens,
      hasExactTokens: measuredTurns > 0,
      measuredTurns,
      totalEvalMs,
      totalDurationMs,
      avgTokPerSec,
      verifiedReceipts,
      latestCommitment,
      shardSummary,
      approxPayloadBytes,
      models: Array.from(modelMap.values()),
      turns,
      persisted: historyConfig.enabled && !effectiveTorLocked && threads.some((t) => t.id === thread.id),
    };
  });

  const unfiledCount = $derived(threads.filter((t) => !t.folder).length);

  const compactShardLabel = $derived.by(() => {
    if (!activeShardBanner) return null;
    const match = activeShardBanner.match(/^(\d+-GPU)/);
    return match ? match[1] : "Sharded";
  });

  function formatShortModelName(model: string): string {
    if (!model) return "No model";
    let clean = model.trim();
    // Drop publisher prefix if present (e.g. "org/model")
    if (clean.includes("/")) {
      clean = clean.slice(clean.lastIndexOf("/") + 1);
    }
    // Strip common GGUF quantization, MoE active-param, instruct, and snapshot suffixes
    clean = clean
      .replace(/\.gguf$/i, "")
      .replace(/:latest$/i, "")
      .replace(/[-:_](?:imatrix|qat|instruct|chat|it|gguf)\b/gi, "")
      .replace(/[-:_](?:i?q[1-8](?:_[0-9a-z]+)*|fp16|bf16|f16|f32|int[48]|mxfp4)\b/gi, "")
      .replace(/[-:_]a\d+(?:\.\d+)?b\b/gi, "")
      .replace(/[-:_]\d{4}\b/g, "");
    // Insert space between multi-letter brand names and version numbers
    // (e.g. "Qwen3.8" -> "Qwen 3.8"), while keeping single-letter version
    // prefixes like "V4.1" or "R1" intact.
    clean = clean.replace(/([a-zA-Z]{2,})(\d+(?:\.\d+)?)/g, "$1 $2");
    const tokens = clean
      .split(/[-_:\s]+/)
      .filter(Boolean)
      .map((tok) => {
        if (/^\d+(?:\.\d+)?[bm]$/i.test(tok)) return tok.toUpperCase();
        if (/^v\d/i.test(tok)) return tok.toUpperCase();
        if (/^[a-z]{1,2}\d/i.test(tok)) return tok.toUpperCase();
        if (tok.toLowerCase() === "deepseek") return "DeepSeek";
        if (tok.toLowerCase() === "qwen") return "Qwen";
        if (tok.toLowerCase() === "gemma") return "Gemma";
        if (tok.toLowerCase() === "llama") return "Llama";
        if (tok.toLowerCase() === "nemotron") return "Nemotron";
        return tok.charAt(0).toUpperCase() + tok.slice(1);
      });
    const result = tokens.join(" ").trim() || model;
    if (result.length <= 24) return result;
    // Preserve trailing parameter size (e.g. "9B", "70B") when shortening long
    // distill names so a 9B distill is never misread as the full flagship model.
    const sizeTok = [...tokens].reverse().find((t) => /^\d+(?:\.\d+)?[BM]$/.test(t));
    if (sizeTok && !result.slice(0, 22).includes(sizeTok)) {
      const budget = Math.max(8, 22 - sizeTok.length - 2);
      return `${result.slice(0, budget).trimEnd()}… ${sizeTok}`;
    }
    return `${result.slice(0, 22).trimEnd()}…`;
  }

  function syncAgentTypeahead() {
    if (!textareaEl || busy || imageCommand || lumenOpen) {
      closeAgentMenu();
      return;
    }
    const caret = textareaEl.selectionStart ?? draft.length;
    const tok = detectDollarToken(draft, caret);
    if (tok) {
      agentTokenSpan = tok;
      agentMenuQuery = tok.query;
      agentMenuIndex = 0;
      agentMenuOpen = true;
    } else if (agentMenuOpen && agentTokenSpan) {
      closeAgentMenu();
    }
  }

  function closeAgentMenu() {
    agentMenuOpen = false;
    agentTokenSpan = null;
    agentMenuQuery = "";
    agentMenuIndex = 0;
  }

  function openAgentPickerFromTray() {
    if (busy) return;
    closeMcpPicker();
    if (agentMenuOpen && !agentTokenSpan) {
      closeAgentMenu();
      return;
    }
    agentTokenSpan = null;
    agentMenuQuery = "";
    agentMenuIndex = 0;
    agentMenuOpen = true;
    textareaEl?.focus();
  }

  function selectAgencyAgent(agent: AgencyAgent) {
    if (agentTokenSpan) {
      const { nextText, nextCaret } = applyDollarSelection(draft, agentTokenSpan);
      draft = nextText;
      queueMicrotask(() => {
        if (textareaEl) {
          textareaEl.setSelectionRange(nextCaret, nextCaret);
          resizeComposer();
        }
      });
    }
    activeAgent = agent;
    closeAgentMenu();
    textareaEl?.focus();
  }

  function handleComposerInput() {
    resizeComposer();
    syncAgentTypeahead();
    slashMenuIndex = 0;
    slashMenuDismissedFor = null;
  }

  // -------------------------------------------------------------------------
  // MCP resources and prompts: a picker in the composer tray and prompts in
  // the `/` menu. Both are gated by `mcpGate` (never Tor, never Public Pool);
  // Rust re-checks approval, Tor and size limits on every read.

  let mcpFormEl = $state<HTMLFormElement | null>(null);

  /** Bumped when a read is abandoned; a read whose token is stale is dropped. */
  let mcpReadToken = 0;

  function closeMcpPicker() {
    mcpMenuOpen = false;
    mcpForm = null;
  }

  /** Drops the read in flight, if any: its result is discarded when it lands. */
  function abandonMcpRead() {
    mcpReadToken += 1;
    mcpLoading = null;
  }

  /** Cancel, Esc or the tray button: closing the picker also abandons its read. */
  function dismissMcpPicker() {
    abandonMcpRead();
    closeMcpPicker();
  }

  /** A turn and its tool continuations own the composer until cleanup. */
  function beginTurn(): AbortController {
    // A pending history load predates this turn, even if it resolves after cleanup.
    threadLoad += 1;
    dismissMcpPicker();
    busy = true;
    activeRequest = new AbortController();
    return activeRequest;
  }

  function toggleMcpPicker() {
    if (!mcpContextAllowed(mcpGate)) return;
    if (mcpMenuOpen || mcpForm) {
      dismissMcpPicker();
      return;
    }
    closeAgentMenu();
    mcpMenuOpen = true;
  }

  function selectSlashItem(item: SlashCommandItem) {
    slashMenuIndex = 0;
    if (item.kind === "skill") {
      draft = `${item.command} `;
      queueMicrotask(() => {
        if (textareaEl) {
          textareaEl.setSelectionRange(draft.length, draft.length);
          resizeComposer();
        }
      });
      textareaEl?.focus();
      return;
    }
    draft = "";
    resizeComposer();
    startMcpPrompt(item.prompt);
  }

  function openMcpForm(form: McpContextForm) {
    mcpMenuOpen = false;
    mcpForm = form;
    requestAnimationFrame(() => mcpFormEl?.querySelector("input")?.focus());
  }

  function startMcpPrompt(prompt: McpPromptOption) {
    if (!mcpContextAllowed(mcpGate) || mcpLoading !== null) return;
    if (prompt.arguments.length === 0) {
      mcpMenuOpen = false;
      void fetchMcpPrompt(prompt, {});
      return;
    }
    openMcpForm({ kind: "prompt", prompt, fields: promptArgumentFields(prompt), values: Object.create(null), problem: null });
  }

  function startMcpTemplate(template: McpTemplateOption) {
    if (!mcpContextAllowed(mcpGate) || mcpLoading !== null) return;
    if (template.variables.length === 0) {
      mcpMenuOpen = false;
      void fetchMcpResource(template, template.uriTemplate);
      return;
    }
    openMcpForm({
      kind: "template",
      template,
      fields: template.variables.map((name) => ({ name, label: name, description: "", required: true })),
      values: Object.create(null),
      problem: null,
    });
  }

  function attachMcpResource(resource: McpResourceOption) {
    if (!mcpContextAllowed(mcpGate)) return;
    void fetchMcpResource(resource, resource.uri);
  }

  async function submitMcpForm() {
    const form = mcpForm;
    if (!form || mcpLoading !== null || !mcpContextAllowed(mcpGate)) return;
    if (form.kind === "prompt") {
      const { arguments: args, missing } = resolvePromptArguments(form.prompt, form.values);
      if (missing.length > 0) {
        form.problem = `Fill in ${missing.join(", ")}.`;
        return;
      }
      await fetchMcpPrompt(form.prompt, args);
      return;
    }
    const uri = expandUriTemplate(form.template.uriTemplate, form.values);
    if (!uri) {
      form.problem = "Fill in every field.";
      return;
    }
    await fetchMcpResource(form.template, uri);
  }

  function mcpErrorText(cause: unknown): string {
    return cause instanceof Error ? cause.message : String(cause);
  }

  /** Shown in the open form, else in the chat's error banner. */
  function reportMcpProblem(message: string) {
    if (mcpForm) mcpForm.problem = message;
    else error = message;
  }

  /**
   * Runs one MCP read for the current chat. A read abandoned meanwhile
   * (Cancel, Esc, the loading pill's ×, a chat switch) is dropped when it lands.
   */
  async function runMcpRead(label: string, read: () => Promise<McpContextAttachment>) {
    if (mcpLoading !== null || !mcpContextAllowed(mcpGate)) return;
    const token = ++mcpReadToken;
    const thread = currentThreadId;
    const live = () => !destroyed && token === mcpReadToken && thread === currentThreadId;
    mcpLoading = label;
    try {
      const item = await read();
      if (live()) addMcpContext(item);
    } catch (cause) {
      if (live()) {
        // An exhausted OAuth refresh can revoke the login and its instructions.
        reportMcpProblem(mcpErrorText(cause));
        void refreshToolsHub();
      }
    } finally {
      if (!destroyed && token === mcpReadToken) mcpLoading = null;
    }
  }

  function fetchMcpResource(source: McpResourceOption | McpTemplateOption, uri: string): Promise<void> {
    return runMcpRead(source.label, async () =>
      attachmentFromResource(await toolsHubApi.readMcpResource(source.serverId, uri, source.revision), newUuid()),
    );
  }

  function fetchMcpPrompt(prompt: McpPromptOption, args: Record<string, string>): Promise<void> {
    return runMcpRead(prompt.label, async () =>
      attachmentFromPrompt(await toolsHubApi.getMcpPrompt(prompt.serverId, prompt.name, args, prompt.revision), newUuid()),
    );
  }

  function addMcpContext(item: McpContextAttachment) {
    // The chat may have moved to the Public Pool or Tor mode during the read.
    if (!mcpContextAllowed(mcpGate)) {
      reportMcpProblem("MCP resources and prompts aren’t available for this chat.");
      return;
    }
    const problem = mcpContextAddProblem(pendingMcpContext, item);
    if (problem) {
      reportMcpProblem(problem);
      return;
    }
    pendingMcpContext = [...pendingMcpContext, item];
    closeMcpPicker();
    textareaEl?.focus();
  }

  function removePendingMcpContext(id: string) {
    pendingMcpContext = pendingMcpContext.filter((item) => item.id !== id);
  }

  function resizeComposer() {
    if (!textareaEl) return;
    textareaEl.style.height = "auto";
    const nextHeight = Math.min(textareaEl.scrollHeight, 200);
    textareaEl.style.height = `${Math.max(nextHeight, 24)}px`;
  }

  function scrollToBottom() {
    if (!messageList) return;
    followReply = true;
    showJumpToBottom = false;
    messageList.scrollTo({ top: messageList.scrollHeight, behavior: "smooth" });
  }

  async function copyReplyWithFeedback(content: string, idx: number) {
    await onCopy(content, "reply");
    copiedMessageIndex = idx;
    if (copiedTimer) clearTimeout(copiedTimer);
    copiedTimer = setTimeout(() => {
      if (!destroyed) copiedMessageIndex = null;
    }, 1500);
  }

  /** Route part of the provenance chip; verification is shown beside it. */
  function provenanceRouteLabel(message: ChatMessage): string {
    const ev = message.evidence;
    if (!ev) return routeLabel("unknown");
    if (ev.route === "local" && message.shardSummary) {
      const m = message.shardSummary.match(/^(\d+-GPU)/);
      return m ? `Local · ${m[1]}` : "Local · Sharded";
    }
    return routeLabel(ev.route);
  }

  /**
   * Plain-English scope of what this reply's provenance does and does not
   * prove. Canary qualification means the receipt was still pending, so only
   * a verified receipt (or spot check) earns the signature claim.
   */
  function provenanceScopeNote(message: ChatMessage): string {
    const ev = message.evidence;
    if (!ev) return "";
    if (ev.route === "local") {
      return message.shardSummary
        ? "Inference ran on this device with helper GPUs from your Trusted Circle — the shard summary lists which devices took part."
        : "Inference ran strictly on this device.";
    }
    if (ev.route === "trusted-circle-sharded" && ev.verification === "local") {
      return "Coordinated locally on this device with Noise-authenticated helper GPUs from your Trusted Circle — does not prove TEE weight attestation or remote non-logging on helpers.";
    }
    if (ev.verification === "receipt-verified" || ev.verification === "spot-checked") {
      return "Proves cryptographic signature & response integrity from the serving peer — does not prove TEE weight attestation or remote non-logging.";
    }
    if (ev.verification === "canary-qualified") {
      return "The serving node passed the canary baseline, but this reply's receipt was still pending — its signature is not verified. Does not prove TEE weight attestation or remote non-logging.";
    }
    return "No receipt was verified for this reply — neither the serving peer's signature nor response integrity is proven.";
  }

  /** Sanitized provenance record: route & tool-count facts only, never prompts, replies, device names or tokens. */
  function provenanceJson(message: ChatMessage): string {
    return JSON.stringify(
      buildProvenanceRecord({
        evidence: message.evidence,
        model: message.model,
        shardSummary: message.shardSummary,
        toolsOffered: message.toolsOffered,
        toolActivities: message.toolActivities,
      }),
      null,
      2,
    );
  }

  async function copyProvenanceWithFeedback(message: ChatMessage, idx: number) {
    await onCopy(provenanceJson(message), "provenance JSON");
    copiedProvenanceIndex = idx;
    if (provenanceCopiedTimer) clearTimeout(provenanceCopiedTimer);
    provenanceCopiedTimer = setTimeout(() => {
      if (!destroyed) copiedProvenanceIndex = null;
    }, 1500);
  }

  function folderThreadCount(folderName: string): number {
    return threads.filter((t) => t.folder === folderName).length;
  }

  async function submitNewFolder() {
    const trimmed = newFolderDraft.trim();
    creatingFolder = false;
    newFolderDraft = "";
    if (!trimmed) return;
    try {
      folders = await chatHistoryApi.createFolder(trimmed);
      selectedFolder = trimmed;
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }

  async function commitRenameFolder(oldName: string) {
    const trimmed = renameFolderDraft.trim();
    renamingFolder = null;
    renameFolderDraft = "";
    if (!trimmed || trimmed === oldName) return;
    try {
      folders = await chatHistoryApi.renameFolder(oldName, trimmed);
      if (selectedFolder === oldName) selectedFolder = trimmed;
      if (currentThreadFolder === oldName) currentThreadFolder = trimmed;
      await refreshHistory();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }

  async function removeFolder(name: string) {
    try {
      folders = await chatHistoryApi.deleteFolder(name);
      if (selectedFolder === name) selectedFolder = "__all__";
      if (currentThreadFolder === name) currentThreadFolder = null;
      await refreshHistory();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }

  async function moveThreadToFolder(threadId: string, folder: string | null) {
    openThreadMenu = null;
    try {
      await chatHistoryApi.moveThread(threadId, { folder });
      if (currentThreadId === threadId) currentThreadFolder = folder;
      await refreshHistory();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }

  async function togglePinThread(thread: ChatThreadSummary) {
    try {
      const nextPinned = !Boolean(thread.pinned);
      await chatHistoryApi.moveThread(thread.id, { pinned: nextPinned });
      if (currentThreadId === thread.id) currentThreadPinned = nextPinned;
      await refreshHistory();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }

  function handleThreadDragStart(event: DragEvent, threadId: string) {
    draggedThreadId = threadId;
    if (event.dataTransfer) {
      event.dataTransfer.setData("application/x-lucid-thread", threadId);
      event.dataTransfer.effectAllowed = "move";
    }
  }

  function handleThreadDragEnd() {
    draggedThreadId = null;
    dragOverFolder = null;
  }

  function handleFolderDragOver(event: DragEvent, targetKey: string) {
    if (!draggedThreadId && !event.dataTransfer?.types?.includes("application/x-lucid-thread")) {
      return;
    }
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = "move";
    dragOverFolder = targetKey;
  }

  function handleFolderDrop(event: DragEvent, targetFolder: string | null) {
    event.preventDefault();
    const id =
      draggedThreadId || event.dataTransfer?.getData("application/x-lucid-thread") || null;
    draggedThreadId = null;
    dragOverFolder = null;
    if (id) {
      void moveThreadToFolder(id, targetFolder);
    }
  }

  let hubRevision = 0;
  function applyToolsHub(next: ToolsHubSnapshot) {
    if (destroyed) return;
    hubRevision += 1;
    if (toolsHub && (mcpServersChanged(toolsHub.state.mcp_servers, next.state.mcp_servers) ||
        next.mcp_locked_by_tor !== toolsHub.mcp_locked_by_tor)) {
      dismissMcpPicker();
      sessionApprovedTools = new Set([...sessionApprovedTools].filter((name) => !name.startsWith("mcp__")));
      if (pendingApproval?.call.function.name.startsWith("mcp__")) pendingApproval.resolve("deny");
      if (mcpInProgress) stop();
    }
    toolsHub = next;
  }

  async function refreshToolsHub() {
    const revision = ++hubRevision;
    try {
      const next = await toolsHubApi.get();
      if (revision === hubRevision) applyToolsHub(next);
    } catch {
      // Tools are optional; never block chat.
    }
  }

  const activeShardBanner = $derived.by(() => {
    if (localOnly || !telemetry) return null;
    const summary = buildShardSummary(telemetry);
    if (!summary) return null;
    const resident = telemetry.cluster.resident_models;
    if (
      resident.length > 0 &&
      selectedModel &&
      !resident.some(
        (r) => r === selectedModel || selectedModel.startsWith(`${r}:`) || r.startsWith(`${selectedModel}:`),
      )
    ) {
      return null;
    }
    return summary;
  });

  const activeToolCount = $derived(toolsHub?.active_tool_definitions.length ?? 0);
  const enabledSkills = $derived(
    (toolsHub?.state.skills ?? []).filter((s) => s.enabled),
  );
  const effectiveTorLocked = $derived(torActive || historyConfig.tor_locked ||
    toolsHub?.mcp_locked_by_tor === true || toolsHub?.tor_active === true);
  // Sticky: once any reply came from the Public Pool, the whole chat is.
  const publicPoolChat = $derived(
    isPublicPoolChat(selectedModel, publicPoolModels, messages.map((m) => m.evidence)),
  );
  /** Why WAV and PDF files can't be attached or sent right now, or null. */
  const fileAttachBlocked = $derived(
    chatFileAttachmentBlocked({ torLocked: effectiveTorLocked, publicPoolChat }),
  );
  /**
   * A chat with audio or PDF attachments, or with MCP resources or prompts
   * (sent, reopened or waiting in the composer), never sends or compacts on
   * the Public Pool.
   */
  const mcpPrivate = $derived(chatHasMcpContext(messages, currentThreadMcpPrivate));
  const publicPoolLock = $derived(
    publicPoolChatBlocked({ publicPoolChat, messages }) ??
      mcpContextPublicPoolBlocked({
        publicPoolChat,
        mcpPrivate,
        messages: [{ mcpContext: pendingMcpContext }],
      }),
  );
  /** MCP context is never offered in Tor mode or on a Public Pool chat. */
  const mcpGate = $derived({ torLocked: effectiveTorLocked, publicPoolChat, busy, mcpInProgress });
  $effect(() => {
    if (!mcpContextAllowed(mcpGate)) dismissMcpPicker();
  });
  const mcpSources = $derived(listMcpContextSources(toolsHub?.state.mcp_servers, mcpGate));
  const mcpSourceCount = $derived(
    mcpSources.resources.length + mcpSources.templates.length + mcpSources.prompts.length,
  );
  /** Skills and (gated) MCP prompts for a lone `/word` in the composer. */
  const slashItems = $derived.by((): SlashCommandItem[] => {
    const query = slashCommandQuery(draft);
    if (query === null || slashMenuDismissedFor === draft || agentMenuOpen || imageCommand) return [];
    return rankSlashCommands(query, toolsHub?.state.skills ?? [], mcpSources.prompts);
  });
  const slashMenuOpen = $derived(slashItems.length > 0 && !busy && mcpForm === null);
  /** Why the pending files can't be numbered (refs ran out), or null. */
  const fileRefProblem = $derived(chatFileRefProblem(messages, pendingFiles));
  /** The Mesh pill: live capabilities this chat can use, by route; paused on the Public Pool. */
  const meshSummary = $derived(
    summarizeMeshCapabilities(capabilityCatalog, {
      localOnly: chatLocalOnly(),
      publicPoolChat,
      imageTool: imageToolAvailable(),
    }),
  );
  const showMeshPill = $derived(!effectiveTorLocked && capabilityCatalog.capabilities.length > 0);

  const networkReadiness = $derived.by<{
    ready: boolean;
    label: string | null;
    cancellable: boolean;
  }>(() => {
    if (!telemetry) {
      return {
        ready: false,
        label: "Connecting to LUCID network…",
        cancellable: false,
      };
    }
    const shortName = selectedModel ? formatShortModelName(selectedModel) : "model";
    const hydratingHelper = telemetry.cluster.helpers.find(
      (h) => h.hydration?.state === "hydrating",
    );
    if (hydratingHelper?.hydration) {
      const h = hydratingHelper.hydration;
      return {
        ready: false,
        label: `Hydrating ${shortName} on helpers (${h.ready_tensors}/${h.total_tensors})…`,
        cancellable: true,
      };
    }
    const activeWarm = telemetry.active_requests.find(
      (req) =>
        req.total_ms === null &&
        (req.endpoint === "activate" ||
          req.phase === "loading" ||
          req.phase === "hydrating"),
    );
    if ((activatingModel && activatingModel === selectedModel) || activeWarm) {
      const targetName = activeWarm?.model
        ? formatShortModelName(activeWarm.model)
        : shortName;
      return {
        ready: false,
        label: `Loading ${targetName} on cluster…`,
        cancellable: true,
      };
    }
    const quorum = telemetry.cluster.quorum ?? telemetry.quorum ?? null;
    if (
      !localOnly &&
      telemetry.cluster.cluster_enabled &&
      quorum &&
      (quorum.state === "waiting" || quorum.state === "blocked")
    ) {
      return {
        ready: false,
        label: `Waiting for cluster network (${quorum.online}/${quorum.required} slices)…`,
        cancellable: false,
      };
    }
    return { ready: true, label: null, cancellable: false };
  });

  function scheduleTelemetryPoll() {
    if (destroyed) return;
    if (telemetryPollTimer) clearTimeout(telemetryPollTimer);
    const delayMs = !networkReadiness.ready || Boolean(activatingModel) ? 1000 : 4000;
    telemetryPollTimer = setTimeout(async () => {
      telemetryPollTimer = null;
      if (destroyed) return;
      await refreshTelemetry();
      scheduleTelemetryPoll();
    }, delayMs);
  }

  let canSend = $derived(!busy && !mcpInProgress && mcpLoading === null && readingAttachments === 0 && (imageCommand
    ? !effectiveTorLocked && lumenReady && /^\/image\s+\S/i.test(draft.trim()) && !imageCommandAttachmentProblem({ images: pendingImages.length, files: pendingFiles.length }) && pendingMcpContext.length === 0 && (!lumenReference || lumenCanEdit)
    : networkReadiness.ready && Boolean(selectedModel) && !publicPoolLock && !fileRefProblem && (draft.trim().length > 0 || pendingImages.length > 0 || pendingFiles.length > 0 || pendingMcpContext.length > 0) && (pendingImages.length === 0 || selectedSupportsVision) && (pendingFiles.length === 0 || !fileAttachBlocked) && (pendingMcpContext.length === 0 || mcpContextAllowed(mcpGate))));

  // Live context gauge: the next request as the context manager would build it.
  let compactCommand = $derived(!imageCommand && COMPACT_COMMAND.test(draft.trim()));
  let contextFactor = $derived(
    contextCalibration && contextCalibration.model === selectedModel ? contextCalibration.factor : null,
  );
  let contextHistory = $derived(buildWireMessages({ systemPrompt: null, transcript: messages, publicPool: publicPoolChat }));
  let contextToolTokens = $derived(estimateRequestTokens([], activeToolDefinitions().definitions));
  let contextUsage = $derived.by((): ContextUsage => {
    const draftText = imageCommand || compactCommand ? "" : draft.trim();
    const { systemPrompt } = resolvePromptAndSkills(draftText);
    let estimated = estimateRequestTokens(contextHistory.messages, null) + contextToolTokens;
    if (systemPrompt) estimated += estimateMessageTokens({ role: "system", content: systemPrompt });
    if (draftText || (!imageCommand && (pendingImages.length > 0 || pendingFiles.length > 0 || pendingMcpContext.length > 0))) {
      estimated += estimateMessageTokens({
        role: "user",
        // Files cost only their manifest: their bytes never enter the prompt.
        // MCP context enters in full.
        content: withMcpContext(
          fileRefProblem ? draftText : withAttachmentManifest(draftText, pendingFilesWithRefs()),
          imageCommand ? [] : pendingMcpContext,
        ),
        images: pendingImages.map((image) => image.dataUrl),
      });
      // New attachments replace the newest earlier images on the wire.
      if (pendingImages.length > 0) estimated -= contextHistory.imagesSent * DEFAULT_IMAGE_TOKENS;
    }
    return measureContextUsage({ estimatedTokens: estimated, factor: contextFactor, contextSize });
  });
  /** Input budget after reserving room for the reply; auto-compact plans against it. */
  let contextInputBudget = $derived(contextBudget(contextSize, outputTokenLimit));
  let contextReplyReserve = $derived(replyReserve(contextSize, outputTokenLimit));
  let autoCompactPercent = $derived(
    Math.round((contextInputBudget / normalizeContextSize(contextSize)) * 100),
  );
  let compactionCount = $derived(messages.filter((m) => m.kind === "compaction").length);
  let canCompact = $derived(
    !busy && !mcpInProgress && mcpLoading === null && Boolean(selectedModel) && networkReadiness.ready && !publicPoolLock && planCompaction(messages) !== null,
  );
  let showContextGauge = $derived(
    !imageCommand && Boolean(selectedModel) && (messages.length > 0 || contextUsage.level !== "normal"),
  );
  let contextGaugeLabel = $derived(
    `Context window: ${formatTokenCount(contextUsage.used)} of ${formatTokenCount(contextUsage.max)} tokens (${contextUsage.percent}%)${contextUsage.calibrated ? "" : ", estimated"}`,
  );

  onMount(() => {
    void refreshTelemetry().then(() => scheduleTelemetryPoll());
    void refreshHistory();
    void refreshToolsHub();
    void refreshCapabilities(true);

    const onGlobalKeydown = (event: KeyboardEvent) => {
      const mod = event.metaKey || event.ctrlKey;
      if (mod && event.key === "\\") {
        event.preventDefault();
        setHistoryOpen(!historyOpen);
      } else if (mod && event.key.toLowerCase() === "k") {
        event.preventDefault();
        if (!historyOpen) {
          setHistoryOpen(true);
        }
        requestAnimationFrame(() => searchInputEl?.focus());
      } else if (mod && event.key.toLowerCase() === "n" && !event.shiftKey) {
        event.preventDefault();
        startNewChat();
        requestAnimationFrame(() => textareaEl?.focus());
      } else if (openThreadMenu && !mod && !event.altKey) {
        const key = event.key.toLowerCase();
        const targetThread = openThreadMenu.thread;
        if (key === "escape") {
          event.preventDefault();
          openThreadMenu = null;
        } else if (key === "p") {
          event.preventDefault();
          openThreadMenu = null;
          void togglePinThread(targetThread);
        } else if (key === "r") {
          event.preventDefault();
          openThreadMenu = null;
          renamingThreadId = targetThread.id;
          renameDraft = targetThread.title;
        } else if (key === "i") {
          event.preventDefault();
          void openThreadInfoModal(targetThread);
        }
      } else if (event.key === "Escape") {
        if (chatInfoThread || chatInfoLoading || chatInfoError) {
          chatInfoThread = null;
          chatInfoLoading = false;
          chatInfoError = null;
        } else if (openThreadMenu) {
          openThreadMenu = null;
        } else if (showSidebarMenu) {
          showSidebarMenu = false;
        } else if (meshPopoverOpen) {
          // Closing removes the popover, so focus inside it goes back to the pill.
          const focusWasInside = Boolean(meshMenuEl?.contains(document.activeElement));
          meshPopoverOpen = false;
          if (focusWasInside) meshMenuEl?.querySelector<HTMLButtonElement>(".mesh-pill")?.focus();
        } else if (lightboxImage) {
          lightboxImage = null;
        } else if (composerExpanded && document.activeElement !== textareaEl) {
          composerExpanded = false;
        }
      }
    };
    const onGlobalPointerDown = (event: MouseEvent) => {
      const target = event.target as Node | null;
      if (showSidebarMenu && (!sidebarMenuEl || !target || !sidebarMenuEl.contains(target))) {
        showSidebarMenu = false;
      }
      if (meshPopoverOpen && (!meshMenuEl || !target || !meshMenuEl.contains(target))) {
        meshPopoverOpen = false;
      }
      if (openThreadMenu && (!threadMenuEl || !target || !threadMenuEl.contains(target))) {
        openThreadMenu = null;
      }
    };
    window.addEventListener("keydown", onGlobalKeydown);
    window.addEventListener("pointerdown", onGlobalPointerDown);
    return () => {
      window.removeEventListener("keydown", onGlobalKeydown);
      window.removeEventListener("pointerdown", onGlobalPointerDown);
    };
  });

  $effect(() => {
    const version = historyVersion;
    if (version > 0) {
      void refreshHistory();
    }
  });

  onDestroy(() => {
    destroyed = true;
    imageIntake.reset();
    fileIntake.reset();
    if (searchTimer) clearTimeout(searchTimer);
    if (copiedTimer) clearTimeout(copiedTimer);
    if (provenanceCopiedTimer) clearTimeout(provenanceCopiedTimer);
    if (activationTimer) clearTimeout(activationTimer);
    if (telemetryPollTimer) clearTimeout(telemetryPollTimer);
    if (pendingApproval) {
      pendingApproval.resolve("deny");
      pendingApproval = null;
    }
    pendingSpillover?.resolve(false);
    pendingMcp?.resolve(null);
    activeRequest?.abort();
  });

  $effect(() => {
    void draft;
    void textareaEl;
    requestAnimationFrame(() => resizeComposer());
  });

  $effect(() => {
    if (models.length === 0) return;

    if (!initializedModel) {
      selectedModel =
        initialModel && models.includes(initialModel) ? initialModel : (models[0] ?? "");
      lastAppliedInitialModel = initialModel ?? null;
      initializedModel = true;
    } else if (
      initialModel &&
      initialModel !== lastAppliedInitialModel &&
      models.includes(initialModel) &&
      !busy
    ) {
      selectedModel = initialModel;
      lastAppliedInitialModel = initialModel;
      scheduleModelActivation(initialModel, true);
    } else if (selectedModel && !models.includes(selectedModel)) {
      // Never under a running turn: what it sends was built for its own model.
      if (!busy) selectedModel = models[0] ?? "";
    } else if (!selectedModel && models.length > 0) {
      selectedModel = models[0];
    }
  });

  $effect(() => {
    const lastMessage = messages.at(-1);
    void lastMessage?.content;
    void lastMessage?.evidence;
    void lastMessage?.status;
    void lastMessage?.statusMessage;
    void lastMessage?.toolActivities?.length;
    void lastMessage?.capabilityArtifacts?.length;
    void pendingApproval;
    void pendingMcp;
    void pendingSpillover;
    if (!messageList || !followReply) return;

    const frame = requestAnimationFrame(() => {
      if (followReply && messageList) messageList.scrollTop = messageList.scrollHeight;
    });
    return () => cancelAnimationFrame(frame);
  });

  function trackScroll() {
    if (!messageList) return;
    const distanceFromBottom =
      messageList.scrollHeight - messageList.scrollTop - messageList.clientHeight;
    followReply = distanceFromBottom <= 48;
    showJumpToBottom = messages.length > 0 && distanceFromBottom > 110;
  }

  function handleSearchInput(value: string) {
    searchQuery = value;
    if (searchTimer) clearTimeout(searchTimer);
    searchTimer = setTimeout(() => {
      void refreshHistory();
    }, 150);
  }

  async function persistCurrentThread() {
    if (!historyConfig.enabled || effectiveTorLocked) return;
    const persistable = messages.filter((m) => m.inHistory);
    if (persistable.length === 0) return;

    const storedMessages: StoredChatMessage[] = persistable.map((m) => ({
      role: m.role,
      content: m.content,
      images: m.images && m.images.length > 0 ? m.images : undefined,
      attachments: storeChatFiles(m.files),
      mcp_context: storeMcpContext(m.mcpContext),
      in_history: true,
      evidence: m.evidence ? storeEvidence(m.evidence) : null,
      shard_summary: m.shardSummary ?? null,
      tool_calls: (m.toolActivities ?? []).map((t) => ({
        id: t.id,
        name: t.name,
        arguments: t.arguments,
        source: t.source,
        status: t.status === "pending" || t.status === "running" ? "done" : t.status,
        output: t.output ?? null,
      })),
      tools_offered: m.toolsOffered ?? null,
      model: m.model ?? null,
      prompt_tokens: m.usage?.prompt_tokens ?? null,
      completion_tokens: m.usage?.completion_tokens ?? null,
      eval_duration_ms: m.usage?.eval_duration_ms ?? null,
      total_duration_ms: m.usage?.total_duration_ms ?? null,
      commitment: m.usage?.commitment ?? null,
      kind: m.kind ?? null,
      truncated: Boolean(m.truncated),
    }));

    try {
      const saved = await chatHistoryApi.saveThread({
        id: currentThreadId,
        mcp_private: mcpPrivate,
        title: currentThreadTitle,
        model: selectedModel || "unknown",
        folder: currentThreadFolder,
        pinned: currentThreadPinned,
        created_at_ms: currentThreadCreatedAt,
        updated_at_ms: Date.now(),
        messages: storedMessages,
      });
      if (!destroyed && saved.id === currentThreadId) {
        currentThreadMcpPrivate ||= restoredMcpPrivacy(saved);
        currentThreadTitle = saved.title;
        currentThreadFolder = saved.folder ?? null;
        currentThreadPinned = Boolean(saved.pinned);
        currentThreadCreatedAt = saved.created_at_ms;
        await refreshHistory();
      }
    } catch {
      // Never fail a chat turn if local persistence hits an error.
    }
  }

  /** Composer state that belongs to one thread: never carried into another. */
  function clearComposerAttachments() {
    imageIntake.reset();
    fileIntake.reset();
    pendingImages = [];
    pendingFiles = [];
    pendingMcpContext = [];
    abandonMcpRead();
    closeMcpPicker();
  }

  /** Bumped by every thread switch; a load that finishes after another switch is dropped. */
  let threadLoad = 0;

  // Wait for the old turn's cleanup (including any history write) before
  // changing currentThreadId. A late continuation never belongs to the new chat.
  function switchAfterMcpStop(next: () => void) {
    if (!mcpInProgress || stopping) return;
    afterMcpStop = next;
    stop();
  }

  async function openThread(threadId: string) {
    if (busy) return switchAfterMcpStop(() => void openThread(threadId));
    dismissMcpPicker();
    const load = ++threadLoad;
    try {
      const loaded = await chatHistoryApi.loadThread(threadId);
      if (destroyed || busy || load !== threadLoad) return;
      clearComposerAttachments();
      currentThreadId = loaded.id;
      currentThreadMcpPrivate = restoredMcpPrivacy(loaded);
      currentThreadTitle = loaded.title;
      currentThreadFolder = loaded.folder ?? null;
      currentThreadPinned = Boolean(loaded.pinned);
      currentThreadCreatedAt = loaded.created_at_ms;
      // Allow Chat approvals belong to one chat, as in `startNewChat`.
      sessionApprovedTools = new Set();
      activeAgent = null;
      closeAgentMenu();
      if (loaded.model && models.includes(loaded.model)) {
        selectedModel = loaded.model;
      }
      lumenReference = null;
      messages = loaded.messages.map((m) => ({
        role: (m.role as ChatMessage["role"]) || "assistant",
        content: m.content,
        images: m.images && m.images.length > 0 ? m.images : undefined,
        // Metadata only: the files' bytes were never stored.
        files: restoreChatFiles(m.attachments),
        // Metadata only: the MCP text was never stored.
        mcpContext: restoreMcpContext(m.mcp_context),
        inHistory: true,
        status: "complete",
        evidence: restoreStoredEvidence(m.evidence),
        shardSummary: m.shard_summary ?? null,
        toolActivities: (m.tool_calls ?? []).map((t) => {
          const savedStatus = (t.status as ToolCallActivity["status"]) ?? "done";
          const normalizedStatus: ToolCallActivity["status"] =
            savedStatus === "pending" || savedStatus === "running" ? "done" : savedStatus;
          return {
            id: t.id,
            name: t.name,
            arguments: t.arguments,
            source: t.source ?? "Tool",
            status: normalizedStatus,
            output: t.output ?? undefined,
          };
        }),
        toolsOffered: typeof m.tools_offered === "number" ? m.tools_offered : null,
        kind: m.kind === "compaction" ? "compaction" : undefined,
        truncated: m.truncated === true,
        model: m.model ?? (m.role === "assistant" ? loaded.model || null : null),
        usage:
          m.prompt_tokens != null ||
          m.completion_tokens != null ||
          m.eval_duration_ms != null ||
          m.total_duration_ms != null ||
          m.commitment != null
            ? {
                prompt_tokens: m.prompt_tokens ?? null,
                completion_tokens: m.completion_tokens ?? null,
                eval_duration_ms: m.eval_duration_ms ?? null,
                total_duration_ms: m.total_duration_ms ?? null,
                commitment: m.commitment ?? null,
              }
            : null,
      }));
      error = null;
      contextNotice = null;
      openSummaryIndex = null;
      expandedEvidenceIndex = null;
      showJumpToBottom = false;
    } catch (err) {
      if (load === threadLoad && !destroyed) error = err instanceof Error ? err.message : String(err);
    }
  }

  async function commitRename(threadId: string) {
    const trimmed = renameDraft.trim();
    renamingThreadId = null;
    if (!trimmed) return;
    try {
      const updated = await chatHistoryApi.renameThread(threadId, trimmed);
      if (currentThreadId === threadId) currentThreadTitle = updated.title;
      await refreshHistory();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }

  async function removeThread(threadId: string) {
    try {
      await chatHistoryApi.deleteThread(threadId);
      if (currentThreadId === threadId) {
        startNewChat();
      }
      await refreshHistory();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }

  function startNewChat() {
    if (busy) return switchAfterMcpStop(startNewChat);
    threadLoad += 1;
    messages = [];
    clearComposerAttachments();
    lumenReference = null;
    error = null;
    currentThreadId = newUuid();
    currentThreadMcpPrivate = false;
    currentThreadTitle = "";
    currentThreadFolder =
      selectedFolder !== "__all__" && selectedFolder !== "__unfiled__" ? selectedFolder : null;
    currentThreadPinned = false;
    currentThreadCreatedAt = 0;
    sessionApprovedTools = new Set();
    activeAgent = null;
    closeAgentMenu();
    expandedEvidenceIndex = null;
    showJumpToBottom = false;
    contextNotice = null;
    openSummaryIndex = null;
  }

  function stop() {
    if (pendingApproval) {
      pendingApproval.resolve("deny");
      pendingApproval = null;
    }
    pendingSpillover?.resolve(false);
    pendingMcp?.resolve(null);
    if (!activeRequest) return;
    stopping = true;
    activeRequest.abort();
  }

  function requestMcpInput(input: McpInputRequired, source: string): Promise<McpResponses | null> {
    const forms = normalizeMcpForms(input);
    followReply = true;
    return new Promise((resolve) => {
      pendingMcp = {
        source,
        round: input.round_trip_count,
        forms,
        requestsRoots: input.requests_roots,
        resolve: (answer) => {
          pendingMcp = null;
          resolve(answer);
        },
      };
    });
  }

  function answerMcpInput(action: McpAction) {
    const card = pendingMcp;
    if (!card) return;
    try {
      card.resolve(buildMcpResponses(card.forms, card.requestsRoots, action));
    } catch (err) {
      card.error = err instanceof Error ? err.message : "Check the input values.";
    }
  }

  /** Why the card asks, after its source. */
  function approvalScopeNote(approval: PendingApproval): string {
    const name = approval.call.function.name;
    if (name === IMAGE_TOOL_NAME) return "Approval required for this image";
    if (capabilityIdForTool(name)) return "Runs on this device or your Trusted Circle; approval required each time";
    if (approval.neverAlways) return "Opens pages or runs scripts in your browser. Requires approval each session";
    return "Approval required for this tool";
  }

  function requestToolApproval(
    call: ChatToolCall,
    preview: ToolArgsPreview,
    displayName: string,
    source: string,
    neverAlways: boolean,
    isRemote = false,
  ): Promise<ToolApprovalDecision> {
    confirmingAlways = false;
    return new Promise((resolve) => {
      pendingApproval = {
        call,
        displayName,
        source,
        isRemote,
        preview,
        neverAlways,
        resolve: (decision) => {
          confirmingAlways = false;
          pendingApproval = null;
          resolve(decision);
        },
      };
    });
  }

  interface OfferedTools {
    definitions: unknown[];
    /** Mesh tools among `definitions`; a turn runs only the ones it offered. */
    meshTools: MeshToolSpec[];
    /** Tools the model can load with `tool_search`. */
    deferredTools: ToolSearchPlan["deferred"];
  }

  function turnScope(): TurnScope {
    return { model: selectedModel, publicPool: publicPoolChat };
  }

  /** Throws unless the chat is still what the turn was built for; call before each send. */
  function requireTurnScope(scope: TurnScope) {
    const problem = turnScopeProblem(scope, turnScope());
    if (problem) throw new Error(problem);
  }

  /** Tool definitions offered to the model on the next request (no side effects). */
  function activeToolDefinitions(pending: PendingInputs = {}): OfferedTools {
    // Public Pool chats never offer local tools, the image and mesh tools included.
    if (publicPoolChat) return { definitions: [], meshTools: [], deferredTools: new Map() };
    const plan = planToolSearch(
      (toolsHub?.active_tool_definitions ?? []).filter(
        (t) => !effectiveTorLocked || !t.name.startsWith("mcp__"),
      ),
    );
    const definitions = [...plan.direct];
    if (imageToolAvailable()) definitions.push(imageToolDefinition().definition);
    let meshTools: MeshToolSpec[] = [];
    if (!effectiveTorLocked) {
      const taken = new Set((toolsHub?.active_tool_definitions ?? []).map((t) => t.name));
      meshTools = meshToolDefinitions(capabilityCatalog, {
        localOnly: chatLocalOnly(),
        inputs: capabilityInputs(pending),
      }).filter((tool) => !taken.has(tool.name));
      definitions.push(...meshTools.map((tool) => tool.definition));
    }
    definitions.push(...plan.search);
    const loaded = searchedTools?.threadId === currentThreadId ? searchedTools.names : [];
    return {
      definitions: withLoadedTools(definitions, loaded, plan.deferred, toolRoom(contextHistory.messages, {
        budgetTokens: contextBudget(contextSize, outputTokenLimit),
        factor: contextFactor,
      }).spare),
      meshTools,
      deferredTools: plan.deferred,
    };
  }

  function resolvePromptAndSkills(rawInput: string, pending: PendingInputs = {}): {
    userContent: string;
    systemPrompt: string | null;
    activeTools: unknown[];
    meshTools: MeshToolSpec[];
    deferredTools: ToolSearchPlan["deferred"];
  } {
    const about = aboutLucid({
      model: selectedModel,
      publicPool: publicPoolChat,
      userTexts: [...messages.filter((m) => m.role === "user").map((m) => m.content), rawInput],
    });
    if (publicPoolChat) {
      // Public Pool turns never leak local timezone, custom instructions,
      // enabled skills, MCP server names/instructions, or tool definitions.
      // An explicitly chosen public MIT Agency Agent persona contains zero
      // private user data and is safe to attach.
      const basePublic =
        `You are a helpful AI assistant. Reply concisely and accurately in plain text or Markdown.\n\n${about}`;
      return {
        userContent: rawInput,
        systemPrompt: activeAgent
          ? `${basePublic}\n\n${formatAgencySystemBlock(activeAgent)}`
          : basePublic,
        activeTools: [],
        meshTools: [],
        deferredTools: new Map(),
      };
    }
    const hub = toolsHub;
    const allSkills = hub?.state.skills ?? [];
    let userContent = rawInput;
    const activeSkills = allSkills.filter((s) => s.enabled);

    // Match optional leading /trigger slash skill command
    const slashMatch = rawInput.match(/^\/([a-zA-Z0-9_-]+)(?:\s+([\s\S]*))?$/);
    if (slashMatch) {
      const trig = slashMatch[1]!.toLowerCase();
      const matched = allSkills.find((s) => s.trigger.toLowerCase() === trig);
      if (matched) {
        if (!activeSkills.some((s) => s.id === matched.id)) {
          activeSkills.push(matched);
        }
        userContent = (slashMatch[2] ?? "").trim() || rawInput;
      }
    }

    const now = new Date();
    const tz = Intl.DateTimeFormat().resolvedOptions().timeZone || "local time";
    const formattedDate = new Intl.DateTimeFormat("en-US", {
      weekday: "long",
      year: "numeric",
      month: "long",
      day: "numeric",
    }).format(now);
    const currentYear = now.getFullYear();

    const { definitions: activeTools, meshTools, deferredTools } = activeToolDefinitions(pending);
    const hasWebSearch = (hub?.active_tool_definitions ?? []).some(
      (t) => t.name === "web_search" || t.name === "web_fetch",
    );

    const hasChromeDevTools = !effectiveTorLocked && (hub?.state.mcp_servers ?? []).some(
      (s) =>
        s.enabled &&
        (s.id === "preset-chrome-devtools" ||
          s.args.some((a) => a.includes("chrome-devtools-mcp"))) &&
        s.discovered_tools.some((t) => t.enabled),
    );

    const temporalGrounding = [
      // The clock time goes with the latest message (`withLocalTime`), not here.
      `Today's local date: ${formattedDate} (${tz}).`,
      `Treat ${currentYear} and today's date above as the present—never assume your training cutoff is today.`,
      hasWebSearch
        ? `When asked about current events, news, market prices, recent releases, or anything time-sensitive, use your web search tools anchored to ${currentYear} / today's date rather than guessing from older training data.`
        : "",
      hasChromeDevTools
        ? "You have Chrome DevTools browser tools enabled for live JavaScript-rendered and logged-in web pages. Prefer browser tools over raw web_fetch when a page relies on client-side rendering, interactive state, or an active login. After opening or navigating a page, use evaluate_script first to read rendered content cleanly in fewer tokens (for example reading main/article or document.body.innerText, headings, tables, or links). Reserve take_snapshot for when you need element UIDs to click, fill forms, or interact with page controls."
        : "",
    ]
      .filter(Boolean)
      .join(" ");

    const uiRenderingHint =
      "LUCID natively renders interactive charts from fenced ```chart blocks containing strict Chart.js JSON (type: line|bar|pie|doughnut|radar|polarArea|scatter|bubble, data: { labels, datasets }, options: { plugins: { title: { display: true, text } } }; pure JSON only, no JS functions), Mermaid diagrams from ```mermaid blocks, KaTeX math, and sandboxed HTML/SVG previews. When the user asks for a chart, graph, plot, or visual data comparison, output a valid ```chart JSON block directly instead of saying you cannot generate charts.";

    const customSystemPrompt = (hub?.state.system_prompt ?? "").trim();
    const skillBlocks = activeSkills.map(
      (s) => `[Skill: ${s.name}]\n${s.instructions.trim()}`,
    );
    const systemPrompt = [
      about,
      temporalGrounding,
      uiRenderingHint,
      activeAgent ? formatAgencySystemBlock(activeAgent) : "",
      customSystemPrompt ? `[User System Instructions]\n${customSystemPrompt}` : "",
      ...skillBlocks,
      ...mcpInstructionBlocks(hub?.state.mcp_servers ?? [], effectiveTorLocked),
    ]
      .filter(Boolean)
      .join("\n\n");

    return { userContent, systemPrompt, activeTools, meshTools, deferredTools };
  }

  /**
   * The request for a turn: the latest compaction summary as a history turn
   * pair (never in the system message), earlier images pruned, and the images
   * still sent converted to a backend-native format.
   */
  async function buildTurnWire(
    systemPrompt: string | null,
    userTurn: ChatRequestMessage,
  ): Promise<ChatRequestMessage[]> {
    const build = buildWireMessages({ systemPrompt, transcript: messages, userTurn, publicPool: publicPoolChat });
    return Promise.all(
      build.messages.map(async (message) =>
        message.images && message.images.length > 0
          ? {
              ...message,
              images: await Promise.all(message.images.map((src) => normalizeWireImageDataUrl(src))),
            }
          : message,
      ),
    );
  }

  /** Anchors later estimates to the prompt size the backend measured for `sent`. */
  function noteCalibration(
    measured: number | null | undefined,
    sent: ChatRequestMessage[],
    tools: unknown[] | null,
    chatTurn: boolean,
  ) {
    if (chatTurn && typeof measured === "number" && measured > 0) {
      lastMeasuredPrompt = { threadId: currentThreadId, tokens: measured };
    }
    const factor = calibrateFromRequest(measured, sent, tools);
    if (factor !== null && selectedModel) {
      contextCalibration = { model: selectedModel, factor };
    }
  }

  function describeContextGuard(trimmedToolResults: number, droppedMessages: number): string | null {
    const parts: string[] = [];
    if (trimmedToolResults > 0) {
      parts.push(`${trimmedToolResults} tool result${trimmedToolResults === 1 ? "" : "s"} shortened`);
    }
    if (droppedMessages > 0) {
      parts.push(`${droppedMessages} earlier message${droppedMessages === 1 ? "" : "s"} left out`);
    }
    if (parts.length === 0) return null;
    return `${parts.join(", ")} to fit the ${formatTokenCount(normalizeContextSize(contextSize))} context window.`;
  }

  /**
   * Summarizes the turns `planCompaction` selects with the active model and
   * inserts the summary before the turns kept verbatim. Every message stays in
   * the scrollback; only the request changes. Returns false if cancelled.
   */
  async function summarizeEarlierTurns(signal: AbortSignal, scope: TurnScope): Promise<boolean> {
    requireTurnScope(scope);
    const plan = planCompaction(messages);
    if (!plan) return false;
    const firstKept = messages[plan.insertAt]!;
    const summaryRequest = buildCompactionRequest(plan, { contextSize, factor: contextFactor, publicPool: scope.publicPool });
    const summaryOutputTokens = replyTokensForRequest({
      contextSize,
      outputTokens: SUMMARY_MAX_OUTPUT_TOKENS,
      estimatedInputTokens: applyCalibration(estimateRequestTokens(summaryRequest), contextFactor),
    });
    let text = "";
    const reply = await streamChatMessage(
      scope.model,
      summaryRequest,
      consumerMode ? false : localOnly,
      signal,
      (chunk) => {
        if (chunk.delta) text += chunk.delta;
      },
      undefined,
      {
        maxOutputTokens: summaryOutputTokens,
        publicPool: scope.publicPool,
        hasAttachments: chatHasFileAttachments(messages) || mcpPrivate,
      },
    );
    if (destroyed || reply.cancelled || signal.aborted) return false;
    noteCalibration(reply.usage?.prompt_tokens, summaryRequest, null, false);
    const summary = cleanSummary(text);
    if (!summary) throw new Error("the model returned an empty summary");
    const insertAt = messages.indexOf(firstKept);
    if (insertAt < 0) throw new Error("the conversation changed while it was being summarized");
    messages.splice(insertAt, 0, {
      role: "system",
      kind: "compaction",
      content: summary,
      inHistory: true,
      evidence: reply.evidence,
    });
    // Compacted-out files keep their chips; their bytes are no longer needed.
    releaseCompactedFiles(messages);
    // Index-keyed UI state would now point at the wrong messages.
    expandedEvidenceIndex = null;
    copiedMessageIndex = null;
    expandedToolOutputs = {};
    openSummaryIndex = null;
    return true;
  }

  /** One-click Compact and `/compact`. */
  async function compactConversation(): Promise<boolean> {
    if (busy || mcpInProgress || mcpLoading !== null || !selectedModel || !networkReadiness.ready) return false;
    if (publicPoolLock) {
      error = publicPoolLock;
      return false;
    }
    if (!planCompaction(messages)) {
      contextNotice = `Nothing to compact yet. The last ${KEEP_RECENT_TURNS} turns always stay verbatim.`;
      return false;
    }
    const request = beginTurn();
    compacting = true;
    error = null;
    contextNotice = null;
    try {
      const compacted = await summarizeEarlierTurns(request.signal, turnScope());
      if (destroyed) return false;
      if (compacted) {
        await persistCurrentThread();
        contextNotice = "Earlier turns compacted. Your full scrollback stays visible above the divider.";
      }
      return compacted;
    } catch (cause) {
      if (destroyed) return false;
      if (!request.signal.aborted) {
        error = `Could not compact this chat: ${cause instanceof Error ? cause.message : String(cause)}`;
      }
      return false;
    } finally {
      activeRequest = undefined;
      if (!destroyed) {
        busy = false;
        compacting = false;
        stopping = false;
      }
    }
  }

  async function send() {
    if (busy || mcpInProgress || mcpLoading !== null || readingAttachments > 0) return;
    if (imageCommand) {
      await sendImage(draft.trim().replace(/^\/image\s*/i, ""));
      return;
    }
    if (compactCommand) {
      if (await compactConversation()) draft = "";
      return;
    }
    const blockedReason = publicPoolLock ?? fileRefProblem;
    if (blockedReason) {
      error = blockedReason;
      return;
    }
    const thread = currentThreadId;
    let attached: string[];
    try {
      attached = await Promise.all(
        pendingImages.map((img) => normalizeWireImageDataUrl(img.dataUrl)),
      );
    } catch (convErr) {
      error = convErr instanceof Error ? convErr.message : String(convErr);
      return;
    }
    if (destroyed || thread !== currentThreadId || busy || mcpInProgress || mcpLoading !== null || publicPoolLock) return;
    // Refs continue the chat's numbering (`audio-2`, `pdf-1`, ...).
    const files = pendingFilesWithRefs();
    // Support direct leading `$slug ...` activation even without clicking the popover.
    let effectiveDraft = draft.trim();
    const leadingAgent = extractLeadingDollarAgent(effectiveDraft);
    if (leadingAgent) {
      activeAgent = leadingAgent.agent;
      closeAgentMenu();
      effectiveDraft = leadingAgent.remainder;
      if (!effectiveDraft && attached.length === 0 && files.length === 0 && pendingMcpContext.length === 0) {
        draft = "";
        resizeComposer();
        textareaEl?.focus();
        return;
      }
    }
    const rawContent =
      effectiveDraft ||
      (attached.length > 0
        ? "Analyze this image."
        : files.length > 0
          ? defaultFilePrompt(files)
          : pendingMcpContext.length > 0
            ? defaultMcpContextPrompt(pendingMcpContext)
            : "");
    if (!rawContent || !selectedModel || busy || !networkReadiness.ready) return;
    if (attached.length > 0 && !selectedSupportsVision) {
      error = firstVisionModel
        ? `Selected model is text-only. Switch to ${firstVisionModel} to analyze images.`
        : "Selected model is text-only. Choose a Vision model to analyze images.";
      return;
    }
    if (files.length > 0 && fileAttachBlocked) {
      error = fileAttachBlocked;
      return;
    }
    // MCP context never leaves on the Public Pool and is never read in Tor mode.
    const mcpItems = pendingMcpContext;
    if (mcpItems.length > 0 && !mcpContextAllowed(mcpGate)) {
      error = effectiveTorLocked
        ? "MCP resources and prompts are unavailable in Tor mode. Remove them to send."
        : (publicPoolLock ?? "MCP resources and prompts need a private model.");
      return;
    }

    const scope = turnScope();
    const pendingInputs: PendingInputs = { images: attached, files };
    const resolved = resolvePromptAndSkills(rawContent, pendingInputs);
    const { userContent } = resolved;
    let { systemPrompt, activeTools, meshTools, deferredTools } = resolved;
    const request = beginTurn();
    error = null;
    contextNotice = null;
    followReply = true;

    const sentDraft = draft;
    const sentImages = pendingImages;
    const sentFiles = pendingFiles;
    const sentMcp = pendingMcpContext;
    const turn = messages.length;
    messages.push(
      {
        role: "user",
        content: rawContent,
        images: attached.length > 0 ? attached : undefined,
        files: files.length > 0 ? files : undefined,
        mcpContext: mcpItems.length > 0 ? mcpItems : undefined,
        inHistory: false,
      },
      {
        role: "assistant",
        content: "",
        inHistory: false,
        status: "streaming",
        toolActivities: [],
      },
    );
    const userMessage = messages[turn]!;
    const assistant = messages[turn + 1]!;
    draft = "";
    pendingImages = [];
    pendingFiles = [];
    pendingMcpContext = [];
    /** Nothing was sent: the message goes back to the composer, files included. */
    const handBack = (message: string | null) => {
      const index = messages.indexOf(userMessage);
      if (index >= 0) messages.splice(index, 2);
      draft = sentDraft;
      pendingImages = sentImages;
      pendingFiles = sentFiles;
      pendingMcpContext = sentMcp;
      error = message;
      activeRequest = undefined;
      busy = false;
      stopping = false;
    };

    // Built again after compaction, once the earlier turns are summarized.
    const buildUserTurn = (): ChatRequestMessage => ({
      role: "user",
      // The model learns each file's ref, name, type and size, never its bytes,
      // and reads attached MCP context in full.
      content: publicPoolChat
        ? withMcpContext(withAttachmentManifest(userContent, files), mcpItems)
        : withLocalTime(withMcpContext(withAttachmentManifest(userContent, files), mcpItems), new Date()),
      images: attached.length > 0 ? attached : undefined,
    });
    let wireMessages: ChatRequestMessage[];
    let note: string | null = null;
    let overflow: string | null = null;
    try {
      wireMessages = await buildTurnWire(systemPrompt, buildUserTurn());
      const budgetTokens = contextBudget(contextSize, outputTokenLimit);
      // Nothing is sent that cannot fit even with every earlier turn left out;
      // compacting earlier turns could not make room for it either.
      const { fit, tools } = fitRequest(wireMessages, activeTools, deferredTools, { budgetTokens, factor: contextFactor });
      activeTools = tools;
      if (!fit.fits) {
        overflow = contextOverflowMessage({
          estimatedTokens: fit.estimatedTokens,
          budgetTokens,
          contextSize,
          kind: "message",
        });
      }
      // Pre-flight: near the limit, compact earlier turns before sending.
      const projected = applyCalibration(estimateRequestTokens(wireMessages, activeTools), contextFactor);
      if (!overflow && autoCompact && projected > budgetTokens && planCompaction(messages)) {
        assistant.statusMessage = "Compacting earlier turns to fit the context window…";
        try {
          if (await summarizeEarlierTurns(request.signal, scope)) {
            // Compaction released the compacted-out files: offer tools only what is left.
            ({ systemPrompt, activeTools, meshTools, deferredTools } = resolvePromptAndSkills(rawContent, pendingInputs));
            wireMessages = await buildTurnWire(systemPrompt, buildUserTurn());
            note = "Earlier turns were compacted automatically.";
          }
        } catch (compactErr) {
          if (request.signal.aborted) throw compactErr;
          note = `Auto-compact failed (${compactErr instanceof Error ? compactErr.message : String(compactErr)}).`;
        }
        if (request.signal.aborted) throw new Error("Cancelled.");
        assistant.statusMessage = null;
      }
      requireTurnScope(scope);
    } catch (prepErr) {
      if (destroyed) return;
      // Stopped or failed before the message was sent (e.g. during auto-compact).
      handBack(request.signal.aborted ? null : prepErr instanceof Error ? prepErr.message : String(prepErr));
      return;
    }
    if (overflow) {
      // Hand the message back to be shortened; nothing was sent or changed.
      handBack(overflow);
      return;
    }

    await runAssistantTurn({
      assistant,
      commit: [userMessage],
      wireMessages,
      activeTools,
      meshTools,
      deferredTools,
      scope,
      request,
      continuation: false,
      note,
    });
  }

  /** Continue: picks up a reply that stopped at the output length limit. */
  async function continueReply() {
    const assistant = messages.at(-1);
    if (busy || mcpInProgress || mcpLoading !== null || !selectedModel || !networkReadiness.ready) return;
    if (!assistant || !canContinueReply(assistant)) return;
    if (publicPoolLock) {
      error = publicPoolLock;
      return;
    }
    const scope = turnScope();
    const { systemPrompt, activeTools, meshTools, deferredTools } = resolvePromptAndSkills("");
    const request = beginTurn();
    error = null;
    contextNotice = null;
    followReply = true;
    let wireMessages: ChatRequestMessage[];
    try {
      wireMessages = await buildTurnWire(systemPrompt, { role: "user", content: CONTINUE_PROMPT });
    } catch (prepErr) {
      if (destroyed) return;
      error = prepErr instanceof Error ? prepErr.message : String(prepErr);
      activeRequest = undefined;
      busy = false;
      return;
    }
    assistant.truncated = false;
    assistant.status = "streaming";
    await runAssistantTurn({
      assistant,
      commit: [],
      wireMessages,
      activeTools,
      meshTools,
      deferredTools,
      scope,
      request,
      continuation: true,
      note: null,
    });
  }

  interface AssistantTurn {
    assistant: ChatMessage;
    /** Messages that join the history once the turn completes. */
    commit: ChatMessage[];
    /** The first round's request; tool rounds append to it. */
    wireMessages: ChatRequestMessage[];
    activeTools: unknown[];
    /** Mesh tools offered in `activeTools`. */
    meshTools: MeshToolSpec[];
    /** Tools the model can still load into `activeTools`. */
    deferredTools: ToolSearchPlan["deferred"];
    /** The model and privacy everything above was built for. */
    scope: TurnScope;
    request: AbortController;
    /** Appending to a reply that stopped at the length limit. */
    continuation: boolean;
    /** Pre-flight outcome to show with the reply (auto-compact). */
    note: string | null;
  }

  async function runAssistantTurn(turn: AssistantTurn) {
    const { assistant, wireMessages, meshTools, deferredTools, scope, request } = turn;
    let { activeTools } = turn;
    // Keep the lock even if Stop prevents committing this user message.
    const newlyPrivate = !currentThreadMcpPrivate && chatHasMcpContext(turn.commit);
    if (newlyPrivate) currentThreadMcpPrivate = true;
    const budgetTokens = contextBudget(contextSize, outputTokenLimit);
    let trimmedToolResults = 0;
    let droppedMessages = 0;
    assistant.contextNote = turn.note;
    try {
      const effectiveLocalOnly = consumerMode ? false : localOnly;
      let cancelled = false;
      let doneReason: string | null = null;
      const executedToolNames = new Set<string>();

      /** Rounds that only loaded tools, which leave the limit for running them. */
      let searchRounds = 0;

      for (let round = 0; round < MAX_TOOL_ROUNDS + searchRounds; round++) {
        // Checked every round: the models can change while an approval waits, and
        // a reply from the pool makes the chat public.
        requireTurnScope(scope);
        const publicRequest = scope.publicPool;
        // Pre-flight and tool-loop guard: every round's request must fit the
        // window, so long Web Browser and MCP sessions shrink old tool output
        // (then the oldest turns) instead of failing.
        const fitOptions = { budgetTokens, factor: contextFactor, keepTurns: turn.continuation ? 2 : 1 };
        const { fit, tools: roundTools } = fitRequest(
          wireMessages,
          publicRequest ? [] : activeTools,
          deferredTools,
          fitOptions,
        );
        activeTools = roundTools;
        if (!fit.fits) {
          throw new Error(
            contextOverflowMessage({
              estimatedTokens: fit.estimatedTokens,
              budgetTokens,
              contextSize,
              kind: round > 0 ? "tool-round" : turn.continuation ? "continue" : "message",
            }),
          );
        }
        trimmedToolResults = Math.max(trimmedToolResults, fit.trimmedToolOutputs);
        droppedMessages = Math.max(droppedMessages, fit.droppedMessages);
        assistant.contextNote =
          [turn.note, describeContextGuard(trimmedToolResults, droppedMessages)].filter(Boolean).join(" ") ||
          null;

        let roundText = "";
        const contentBeforeRound = assistant.content;
        const offeredToolNames = new Set<string>();
        for (const entry of roundTools) {
          const fnName = toolDefinitionName(entry);
          if (fnName) offeredToolNames.add(fnName);
        }
        const availableTools = new Set(publicRequest ? [] : [...offeredToolNames, ...deferredTools.keys()]);
        availableTools.delete(TOOL_SEARCH_NAME);
        assistant.toolsOffered = Math.max(assistant.toolsOffered ?? 0, availableTools.size);
        // Earlier rounds and the reply being continued; this round's chunks
        // are replaced by its terminal evidence.
        const priorEvidence = assistant.evidence ?? null;
        let roundEvidence: ChatEvidence | null = null;
        const reply = await streamChatMessage(
          scope.model,
          fit.messages,
          effectiveLocalOnly,
          request.signal,
          (chunk) => {
            if (destroyed) return;
            if (chunk.status_message && !assistant.content) {
              assistant.statusMessage = chunk.status_message;
            }
            if (chunk.delta) {
              roundText += chunk.delta;
              assistant.content += chunk.delta;
              assistant.statusMessage = null;
            }
            if (chunk.evidence) {
              roundEvidence = chunk.evidence;
              assistant.evidence = mergeTurnEvidence(priorEvidence, roundEvidence);
            }
          },
          roundTools,
          // Never ask for more output than the window has left after this
          // request, so input plus requested output always fits.
          {
            maxOutputTokens: replyTokensForRequest({
              contextSize,
              outputTokens: outputTokenLimit,
              estimatedInputTokens: fit.estimatedTokens,
            }),
            publicPool: publicRequest,
            hasAttachments: chatHasFileAttachments(messages) || mcpPrivate,
          },
        );
        if (destroyed) return;
        noteCalibration(reply.usage?.prompt_tokens, fit.messages, roundTools, true);
        doneReason = reply.done_reason ?? null;

        roundEvidence = reply.evidence ?? roundEvidence;
        assistant.evidence = mergeTurnEvidence(priorEvidence, roundEvidence);
        assistant.model = scope.model || assistant.model || null;
        if (reply.usage) {
          const prev = assistant.usage;
          assistant.usage = {
            prompt_tokens: sumOptional(prev?.prompt_tokens, reply.usage.prompt_tokens),
            completion_tokens: sumOptional(prev?.completion_tokens, reply.usage.completion_tokens),
            eval_duration_ms: sumOptional(prev?.eval_duration_ms, reply.usage.eval_duration_ms),
            total_duration_ms: sumOptional(prev?.total_duration_ms, reply.usage.total_duration_ms),
            commitment: reply.usage.commitment ?? prev?.commitment ?? null,
          };
        }
        if (reply.cancelled) {
          cancelled = true;
          break;
        }

        const isSharded = reply.evidence?.route === "trusted-circle-sharded";
        if (isSharded) {
          await refreshTelemetry();
          if (!destroyed) {
            assistant.shardSummary = buildShardSummary(telemetry);
          }
        }

        const replyRoute = reply.evidence?.route ?? "unknown";
        const leakedCall =
          offeredToolNames.size > 0
            ? extractLeakedReActToolCall(roundText, new Set([...offeredToolNames, ...deferredTools.keys()]))
            : null;
        let effectiveToolCalls = reply.tool_calls ?? [];

        if (effectiveToolCalls.length > 0 && leakedCall) {
          // Model emitted both native tool_calls and a raw ReAct JSON echo;
          // hide the redundant JSON block from the chat bubble.
          assistant.content = contentBeforeRound;
          roundText = "";
        } else if (effectiveToolCalls.length === 0 && leakedCall) {
          if (executedToolNames.has(leakedCall.function.name)) {
            // Post-tool duplicate echo (e.g. Gemma 4 echoing its own
            // `generate_image` ReAct JSON after the artifact already rendered).
            assistant.content = contentBeforeRound;
            break;
          }
          if (!publicRequest && !publicPoolChat && routePermitsLocalTools(replyRoute)) {
            // Promote allowlisted ReAct JSON slip into the standard tool-call
            // pipeline (still gated by approval modal & argument validation).
            assistant.content = contentBeforeRound;
            roundText = "";
            effectiveToolCalls = [{ ...leakedCall, id: `${leakedCall.id}-${round}` }];
          }
        }

        // If no verified tool calls were requested, we're done!
        if (effectiveToolCalls.length === 0) {
          break;
        }

        // Nothing runs on this device for a Public Pool or unverified reply:
        // no approval prompt, no auto-approval, and no result goes back.
        if (publicRequest || publicPoolChat || !routePermitsLocalTools(replyRoute)) {
          assistant.toolActivities = [
            ...(assistant.toolActivities ?? []),
            ...effectiveToolCalls.map((call, i) => ({
              id: call.id || `${round}-refused-${i}`,
              name: call.function.name,
              arguments: call.function.arguments,
              source: routeLabel(replyRoute),
              status: "denied" as const,
              output: PUBLIC_TOOL_REFUSAL,
            })),
          ];
          break;
        }

        // Record the assistant's tool-call turn on the wire history.
        wireMessages.push({
          role: "assistant",
          content: roundText,
          tool_calls: effectiveToolCalls,
        });

        let loadedNow = false;
        let ranTool = false;
        for (const call of effectiveToolCalls) {
          if (destroyed || request.signal.aborted) {
            cancelled = true;
            break;
          }
          const search = answerToolSearch(
            call,
            deferredTools,
            offeredToolNames,
            activeTools,
            toolRoom(wireMessages, fitOptions),
          );
          if (search) {
            loadedNow ||= search.load.some((name) => !offeredToolNames.has(name));
            activeTools = search.definitions;
            const sent = activeTools.map((entry) => toolDefinitionName(entry) ?? "");
            searchedTools = {
              threadId: currentThreadId,
              names: new Set(sent.filter((name) => deferredTools.has(name))),
            };
            wireMessages.push({
              role: "tool",
              tool_call_id: call.id,
              name: call.function.name,
              content: search.answer,
            });
            continue;
          }
          ranTool = true;
          const isImageTool = call.function.name === IMAGE_TOOL_NAME;
          // Only mesh tools this turn offered: a Tools Hub tool may share a name.
          const isMeshTool = meshTools.some((t) => t.name === call.function.name);
          // Image and mesh capabilities: never auto-approved, approval is once only.
          const isCapabilityTool = isImageTool || isMeshTool;
          const spec = isImageTool
            ? imageToolAvailable() ? imageToolDefinition() : undefined
            : isMeshTool
              ? meshTools.find((t) => t.name === call.function.name)
              : toolsHub?.active_tool_definitions.find((t) => t.name === call.function.name);
          const displayName = spec?.display_name ?? call.function.name;
          const source = spec?.source ?? "Tool";

          const activityIdx = (assistant.toolActivities ?? []).length;
          const updateActivity = (patch: Partial<ToolCallActivity>) => {
            assistant.toolActivities = (assistant.toolActivities ?? []).map((item, i) =>
              i === activityIdx ? { ...item, ...patch } : item,
            );
          };

          assistant.toolActivities = [
            ...(assistant.toolActivities ?? []),
            {
              id: call.id || `${round}-${activityIdx}`,
              name: displayName,
              arguments: call.function.arguments,
              source,
              status: "pending",
            },
          ];

          const turnIsLocal = reply.evidence?.route === "local";
          const routeAllowsTrust = routePermitsLocalTools(replyRoute);
          const safeAutoApprove = Boolean(spec && "safe_auto_approve" in spec && spec.safe_auto_approve);
          const neverAlways = isNeverAlwaysAllowTool(call.function.name, spec);
          // A browser tool saved as Always before that was refused still asks.
          const savedAlways =
            (toolsHub?.state.always_allowed_tools ?? []).includes(call.function.name) && !neverAlways;
          const autoApproved = routeAllowsTrust && !isCapabilityTool && (
            safeAutoApprove || savedAlways || sessionApprovedTools.has(call.function.name));
          /** The operator's answer on the card; null when none was shown. */
          let approvalGrant: ToolApprovalGrant | null = null;
          /** What runs: the call's arguments, or exactly what the approval card showed. */
          let runArgs: unknown = call.function.arguments;

          let allowed = autoApproved;
          if (!autoApproved && (!isCapabilityTool || spec)) {
            const approvalSource = turnIsLocal ? source : `${source} · Requested by Trusted Circle`;
            const preview = toolArgsPreview(call.function.arguments);
            const decision = await requestToolApproval(call, preview, displayName, approvalSource, neverAlways, !turnIsLocal);
            if (decision !== "deny") {
              runArgs = JSON.parse(preview.json);
              approvalGrant = decision;
            }
            if (!routeAllowsTrust) {
              allowed = false;
            } else if (isCapabilityTool && decision !== "deny") {
              allowed = true;
            } else if (decision === "session" || decision === "always") {
              // execute_chat_tool persists Always while authorizing this
              // exact call, serialized with endpoint edits and sign-out.
              sessionApprovedTools = new Set([...sessionApprovedTools, call.function.name]);
              allowed = true;
            } else if (decision === "once") {
              allowed = true;
            } else {
              allowed = false;
            }
          }

          if (destroyed || request.signal.aborted) {
            cancelled = true;
            updateActivity({ status: "denied", output: "Cancelled." });
            break;
          }

          let toolResultText = "";
          if (isCapabilityTool && !spec) {
            updateActivity({ status: "denied", output: "Not available in this chat." });
            toolResultText = "This tool is not available in this chat.";
          } else if (!allowed) {
            updateActivity({ status: "denied", output: "Denied by user." });
            toolResultText = "User denied permission to run this tool.";
          } else {
            updateActivity({ status: "running" });
            try {
              let execResult: MeshExecution;
              if (isMeshTool) {
                const parsed = parseMeshToolCall(call.function.name, runArgs, capabilityInputs({}, [...turn.commit, assistant]), {
                  catalog: capabilityCatalog,
                  localOnly: chatLocalOnly(),
                });
                execResult = await runMeshCapability(parsed, runArgs, assistant, request.signal);
              } else if (isImageTool) {
                const args = runArgs;
                // LUMEN's limits, for both the engine and the mesh path.
                const { prompt, width, height, seed } = parseImageToolArgs(args);
                if (imageBackend() === "mesh") {
                  // Cross-peer LUMEN and bridged studio image models, ranked by lucidd.
                  const params: Record<string, unknown> = { prompt };
                  if (width !== undefined && height !== undefined) {
                    params.width = width;
                    params.height = height;
                  }
                  if (seed !== undefined) params.seed = seed;
                  execResult = await runMeshCapability(
                    { capability_id: capabilityIdForTool(IMAGE_TOOL_NAME)!, params, input: null },
                    args,
                    assistant,
                    request.signal,
                  );
                } else {
                  const image = await runImage(prompt, request.signal, assistant, { width, height, seed });
                  execResult = { ok: true, source: "LUMEN · Engine", output: JSON.stringify({
                    model: image.model, width: image.width, height: image.height, verified: true,
                  }) };
                }
              } else {
                const result = await toolsHubApi.executeTool(call.function.name, runArgs ?? {}, {
                  requestId: reply.request_id,
                  callId: call.id || null,
                  approvalGrant,
                  threadId: currentThreadId,
                });
                mcpInProgress = Boolean(result.input_required);
                const finished = await finishMcpToolCall(result, request.signal, requestMcpInput)
                  .finally(() => { mcpInProgress = false; });
                if (!finished) {
                  updateActivity({ status: "denied", output: "Cancelled." });
                  cancelled = true;
                  break;
                }
                execResult = finished;
                if (approvalGrant === "always" || (!finished.ok && call.function.name.startsWith("mcp__"))) {
                  await refreshToolsHub();
                }
              }
              updateActivity({
                status: execResult.ok ? "done" : execResult.denied ? "denied" : "error",
                source: execResult.source,
                output: execResult.output,
              });
              toolResultText = execResult.ok || execResult.denied
                ? execResult.output
                : `Tool error: ${execResult.output}`;
            } catch (toolErr) {
              if (request.signal.aborted) {
                updateActivity({ status: "denied", output: "Cancelled." });
                cancelled = true;
                break;
              }
              const errMsg = toolErr instanceof Error ? toolErr.message : String(toolErr);
              if (call.function.name.startsWith("mcp__")) await refreshToolsHub();
              updateActivity({
                status: "error",
                output: errMsg,
              });
              toolResultText = `Tool error: ${errMsg}`;
            }
          }

          executedToolNames.add(call.function.name);
          wireMessages.push({
            role: "tool",
            tool_call_id: call.id,
            name: call.function.name,
            content: toolResultText,
          });
        }

        if (request.signal.aborted) cancelled = true;
        if (cancelled) break;
        if (loadedNow && !ranTool && searchRounds < MAX_SEARCH_ROUNDS) searchRounds += 1;
        if (assistant.content && !assistant.content.endsWith("\n\n")) {
          assistant.content += "\n\n";
        }
      }

      // A continuation that was stopped is still cut off, so keep offering Continue.
      cancelled ||= request.signal.aborted;
      assistant.truncated = replyTruncated(doneReason, cancelled, turn.continuation);
      assistant.status = cancelled ? "stopped" : "complete";
      if (!cancelled || turn.continuation) {
        for (const message of turn.commit) message.inHistory = true;
        assistant.inHistory = true;
      }
      if (assistant.inHistory || newlyPrivate) await persistCurrentThread();
    } catch (cause) {
      if (destroyed) return;
      if (turn.continuation) {
        // The reply before the failed continuation is still valid history.
        assistant.status = "complete";
        assistant.truncated = true;
      } else {
        assistant.status = "interrupted";
        // An interrupted reply claims nothing, but a chat that reached the
        // pool stays Public Pool.
        const ev = assistant.evidence;
        assistant.evidence =
          ev?.route === "public-pool"
            ? { ...ev, receipt_verified: null, verification: "unknown" }
            : null;
      }
      error = cause instanceof Error ? cause.message : String(cause);
      if (newlyPrivate) await persistCurrentThread();
    } finally {
      pendingApproval = null;
      pendingSpillover?.resolve(false);
      activeRequest = undefined;
      if (!destroyed) {
        busy = false;
        stopping = false;
        void refreshCapabilities();
        const next = afterMcpStop;
        afterMcpStop = undefined;
        next?.();
      }
    }
  }

  async function regenerateLastReply() {
    if (busy || mcpInProgress || mcpLoading !== null || readingAttachments > 0 || messages.length < 2) return;
    const last = messages.at(-1);
    const prevUser = messages.at(-2);
    if (!last || last.role !== "assistant" || !prevUser || prevUser.role !== "user") return;
    // Refuse before anything is removed: files reopened from history have no bytes to re-send.
    const problem =
      publicPoolLock ??
      regenerateAttachmentProblem(prevUser.files) ??
      regenerateMcpContextProblem(prevUser.mcpContext);
    if (problem) {
      error = problem;
      return;
    }
    const promptText = prevUser.content;
    const promptImages = prevUser.images ?? [];
    messages = messages.slice(0, -2);
    expandedEvidenceIndex = null;
    draft = promptText;
    pendingImages = promptImages.map((dataUrl, i) => ({
      id: newUuid(),
      name: `image-${i + 1}.jpg`,
      dataUrl,
      width: 0,
      height: 0,
      kb: Math.max(1, Math.round((dataUrl.length * 0.75) / 1024)),
    }));
    pendingFiles = (prevUser.files ?? []).flatMap((file) =>
      file.base64
        ? [{ id: newUuid(), name: file.name, mime: file.mime, byte_len: file.byte_len, base64: file.base64 }]
        : [],
    );
    pendingMcpContext = (prevUser.mcpContext ?? []).filter((item) => item.text !== undefined);
    await send();
  }

  function handleKeydown(event: KeyboardEvent) {
    if (slashMenuOpen) {
      const count = slashItems.length;
      if (event.key === "ArrowDown") {
        event.preventDefault();
        slashMenuIndex = (slashMenuIndex + 1) % count;
        return;
      }
      if (event.key === "ArrowUp") {
        event.preventDefault();
        slashMenuIndex = (slashMenuIndex - 1 + count) % count;
        return;
      }
      const picked = slashItems[Math.min(slashMenuIndex, count - 1)];
      if (
        picked &&
        !event.shiftKey &&
        (event.key === "Tab" || (event.key === "Enter" && !slashEnterSends(draft, picked)))
      ) {
        event.preventDefault();
        selectSlashItem(picked);
        return;
      }
      if (event.key === "Escape") {
        event.preventDefault();
        slashMenuDismissedFor = draft;
        return;
      }
    }
    if ((mcpMenuOpen || mcpForm) && event.key === "Escape") {
      event.preventDefault();
      dismissMcpPicker();
      return;
    }
    if (agentMenuOpen) {
      if (event.key === "ArrowDown") {
        event.preventDefault();
        if (agentMenuItems.length > 0) {
          agentMenuIndex = (agentMenuIndex + 1) % agentMenuItems.length;
        }
        return;
      }
      if (event.key === "ArrowUp") {
        event.preventDefault();
        if (agentMenuItems.length > 0) {
          agentMenuIndex = (agentMenuIndex - 1 + agentMenuItems.length) % agentMenuItems.length;
        }
        return;
      }
      if ((event.key === "Enter" || event.key === "Tab") && !event.shiftKey && agentMenuItems.length > 0) {
        event.preventDefault();
        const picked = agentMenuItems[agentMenuIndex];
        if (picked) selectAgencyAgent(picked);
        return;
      }
      if (event.key === "Escape") {
        event.preventDefault();
        closeAgentMenu();
        return;
      }
    }
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      if (!canSend || busy) return;
      void send();
    }
  }

  async function copyTranscript() {
    const lines = [
      `# LUCID Chat Transcript (${selectedModel || "unknown"})`,
      "",
      ...messages.flatMap((m) => {
        if (m.kind === "compaction") {
          return ["---", "", "_Earlier turns compacted. Summary sent to the model:_", "", m.content, "", "---", ""];
        }
        const meta: string[] = [];
        if (m.evidence) {
          meta.push(`Route: ${routeLabel(m.evidence.route)}`);
          meta.push(`Verification: ${evidenceVerificationLabel(m.evidence)}`);
        }
        const header =
          m.role === "user"
            ? "## You"
            : `## Assistant${meta.length > 0 ? ` (${meta.join(" · ")})` : ""}`;
        const artifacts = [
          ...(m.files ?? []).map((file) => `_${file.ref}: ${file.name}, ${file.mime}, ${formatBytes(file.byte_len)}_`),
          ...(m.capabilityArtifacts ?? []).map(
            ({ artifact, ref }) =>
              `_${ref}: ${artifact.output_mime}, Route: ${capabilityRouteLabel(artifact.route)}, Verification: ${capabilityVerificationLabel(artifact.verification)}, ${displayProviderName(artifact)}, SHA-256 ${artifact.artifact_sha256}_`,
          ),
        ];
        return [header, "", m.content || "_(no text)_", "", ...(artifacts.length ? [...artifacts, ""] : [])];
      }),
    ];
    await onCopy(lines.join("\n"), "chat transcript");
  }
</script>

{#snippet fileIcon(mime: string)}
  {#if chatFileKind(mime) === "pdf"}
    <svg class="file-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M9.5 1.75H4.25a1.5 1.5 0 0 0-1.5 1.5v9.5a1.5 1.5 0 0 0 1.5 1.5h7.5a1.5 1.5 0 0 0 1.5-1.5V5.5L9.5 1.75Z" />
      <path d="M9.5 1.75V5.5h3.75M5.5 8.75h5M5.5 11.25h3.5" />
    </svg>
  {:else}
    <svg class="file-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" aria-hidden="true">
      <path d="M2.5 6.5v3M5 4.5v7M7.5 2.5v11M10 5v6M12.5 7v2" />
    </svg>
  {/if}
{/snippet}

{#snippet mcpIcon(kind: "resource" | "prompt")}
  <svg class="file-icon" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    {#if kind === "prompt"}
      <path d="M2.75 3.25h10.5v7.5H8.5l-3 2.5v-2.5H2.75z" />
      <path d="M5.25 6h5.5M5.25 8h3.5" />
    {:else}
      <path d="M8 1.75c3.04 0 5.5.9 5.5 2s-2.46 2-5.5 2-5.5-.9-5.5-2 2.46-2 5.5-2Z" />
      <path d="M2.5 3.75v8.5c0 1.1 2.46 2 5.5 2s5.5-.9 5.5-2v-8.5M2.5 8c0 1.1 2.46 2 5.5 2s5.5-.9 5.5-2" />
    {/if}
  </svg>
{/snippet}

{#snippet composerCard()}
  <div class="composer-card-anchor">
    {#if slashMenuOpen}
      <div class="agency-popover mcp-popover" role="listbox" aria-label="Skills and MCP prompts">
        <div class="agency-popover-head">
          <span>{mcpSources.prompts.length > 0 ? "Skills & MCP prompts" : "Skills"}</span>
          <span>{slashItems.length}</span>
        </div>
        <div class="agency-popover-list">
          {#each slashItems as item, idx (item.key)}
            <button
              type="button"
              class="agency-opt"
              class:selected={idx === slashMenuIndex}
              role="option"
              aria-selected={idx === slashMenuIndex}
              onmouseenter={() => (slashMenuIndex = idx)}
              onmousedown={(e) => {
                e.preventDefault();
                selectSlashItem(item);
              }}
            >
              <div class="agency-opt-top">
                <span class="agency-opt-slug">{item.command}</span>
                <span class="agency-opt-name">{item.label}</span>
                <span class="agency-opt-div">{item.kind === "skill" ? "Skill" : `MCP · ${item.prompt.serverName}`}</span>
              </div>
              {#if item.detail}
                <div class="agency-opt-vibe">{item.detail}</div>
              {/if}
            </button>
          {/each}
        </div>
        <div class="agency-popover-foot">
          <span>{publicPoolChat ? "MCP prompts are off for Public Pool chats" : "Enter to choose"}</span>
          <span>Esc to close</span>
        </div>
      </div>
    {/if}
    {#if mcpMenuOpen && mcpContextAllowed(mcpGate)}
      <div class="agency-popover mcp-popover" role="dialog" aria-label="MCP resources and prompts">
        <div class="agency-popover-head">
          <span>MCP resources & prompts</span>
          <span>{mcpSourceCount}</span>
        </div>
        <div class="agency-popover-list">
          {#if mcpSourceCount === 0}
            <div class="agency-popover-empty">No MCP resources or prompts yet. Use Test & Discover in Tools Hub.</div>
          {/if}
          {#if mcpSources.resources.length > 0}
            <div class="mcp-group-label">Resources</div>
            {#each mcpSources.resources as resource (resource.key)}
              <button
                type="button"
                class="agency-opt"
                disabled={mcpLoading !== null}
                title={resource.uri}
                onclick={() => attachMcpResource(resource)}
              >
                <div class="agency-opt-top">
                  <span class="agency-opt-name">{resource.label}</span>
                  <span class="agency-opt-div">{resource.serverName}</span>
                </div>
                <div class="agency-opt-vibe">{resource.description || resource.uri}</div>
              </button>
            {/each}
          {/if}
          {#if mcpSources.templates.length > 0}
            <div class="mcp-group-label">Resource templates</div>
            {#each mcpSources.templates as template (template.key)}
              <button
                type="button"
                class="agency-opt"
                disabled={mcpLoading !== null}
                title={template.uriTemplate}
                onclick={() => startMcpTemplate(template)}
              >
                <div class="agency-opt-top">
                  <span class="agency-opt-name">{template.label}</span>
                  <span class="agency-opt-div">{template.serverName}</span>
                </div>
                <div class="agency-opt-vibe">{template.description || template.uriTemplate}</div>
              </button>
            {/each}
          {/if}
          {#if mcpSources.prompts.length > 0}
            <div class="mcp-group-label">Prompts</div>
            {#each mcpSources.prompts as prompt (prompt.key)}
              <button
                type="button"
                class="agency-opt"
                disabled={mcpLoading !== null}
                onclick={() => startMcpPrompt(prompt)}
              >
                <div class="agency-opt-top">
                  <span class="agency-opt-slug">/{prompt.name}</span>
                  <span class="agency-opt-name">{prompt.label}</span>
                  <span class="agency-opt-div">{prompt.serverName}</span>
                </div>
                {#if prompt.description}
                  <div class="agency-opt-vibe">{prompt.description}</div>
                {/if}
              </button>
            {/each}
          {/if}
        </div>
        <div class="agency-popover-foot">
          <span>{mcpLoading ? `Fetching ${mcpLoading}…` : "Attached as context to your next message"}</span>
          <span>Esc to close</span>
        </div>
      </div>
    {/if}
    {#if mcpForm && mcpContextAllowed(mcpGate)}
      <div
        class="agency-popover mcp-popover"
        role="dialog"
        aria-label={mcpForm.kind === "prompt" ? `MCP prompt ${mcpForm.prompt.label}` : `MCP resource ${mcpForm.template.label}`}
      >
        <div class="agency-popover-head">
          <span>{mcpForm.kind === "prompt" ? `MCP prompt · ${mcpForm.prompt.label}` : `MCP resource · ${mcpForm.template.label}`}</span>
          <span>{mcpForm.kind === "prompt" ? mcpForm.prompt.serverName : mcpForm.template.serverName}</span>
        </div>
        <form
          class="mcp-form"
          bind:this={mcpFormEl}
          onsubmit={(e) => {
            e.preventDefault();
            void submitMcpForm();
          }}
        >
          {#each mcpForm.fields as field (field.name)}
            <label class="mcp-field">
              <span class="mcp-field-label">{field.label}{field.required ? " (required)" : ""}</span>
              <input
                type="text"
                value={mcpForm.values[field.name] ?? ""}
                placeholder={field.description || field.name}
                maxlength={8192}
                disabled={mcpLoading !== null}
                oninput={(e) => {
                  if (mcpForm) {
                    mcpForm.values[field.name] = e.currentTarget.value;
                    mcpForm.problem = null;
                  }
                }}
                onkeydown={(e) => {
                  if (e.key === "Escape") {
                    e.preventDefault();
                    dismissMcpPicker();
                    textareaEl?.focus();
                  }
                }}
              />
            </label>
          {/each}
          {#if mcpForm.kind === "template"}
            <div class="mcp-form-hint">{mcpForm.template.uriTemplate}</div>
          {/if}
          {#if mcpForm.problem}
            <div class="mcp-form-problem" role="alert">{mcpForm.problem}</div>
          {/if}
          <div class="mcp-form-actions">
            <button type="button" class="ghost small" onclick={dismissMcpPicker}>Cancel</button>
            <button type="submit" class="primary small" disabled={mcpLoading !== null}>
              {mcpLoading ? "Fetching…" : "Attach"}
            </button>
          </div>
        </form>
      </div>
    {/if}
    {#if agentMenuOpen}
      <div class="agency-popover" role="listbox" aria-label="Specialists">
        <div class="agency-popover-head">
          <span>{agentMenuQuery ? "Specialists" : "Featured specialists"}</span>
          <span>
            {agentMenuQuery
              ? `${agentMenuItems.length} / ${agencyCatalog.agent_count}`
              : `$ · ${agencyCatalog.agent_count}`}
          </span>
        </div>
        <div class="agency-popover-list">
          {#if agentMenuItems.length === 0}
            <div class="agency-popover-empty">No matching specialists</div>
          {:else}
            {#each agentMenuItems as item, idx (item.slug)}
              {@const divMeta = getDivisionMeta(item.division)}
              <button
                type="button"
                class="agency-opt"
                class:selected={idx === agentMenuIndex}
                role="option"
                aria-selected={idx === agentMenuIndex}
                onmouseenter={() => (agentMenuIndex = idx)}
                onmousedown={(e) => {
                  e.preventDefault();
                  selectAgencyAgent(item);
                }}
              >
                <div class="agency-opt-top">
                  <span
                    class="agency-dot"
                    style={divMeta?.color ? `background:${divMeta.color}` : undefined}
                    aria-hidden="true"
                  ></span>
                  <span class="agency-opt-name">{item.name}</span>
                  <span class="agency-opt-slug">${item.slug}</span>
                  <span class="agency-opt-div">{divMeta?.label ?? item.division}</span>
                </div>
                <div class="agency-opt-vibe">{item.vibe || item.description}</div>
              </button>
            {/each}
          {/if}
        </div>
        <div class="agency-popover-foot">
          <span>Agency Agents · {agencyCatalog.agent_count} specialists · MIT</span>
          <span>Esc to close</span>
        </div>
      </div>
    {/if}
  <div class="composer-card" class:expanded={composerExpanded}>
    {#if !effectiveTorLocked && (lumenOpen || imageCommand)}
      <div class="lumen-strip" aria-label="Image generation options">
        {#if !lumenReady}
          <div class="lumen-setup-row">
            <div class="lumen-setup-copy">
              <span class="lumen-status-dot warn" aria-hidden="true"></span>
              <span>
                {lumenStatus.configured
                  ? "Import an image model in Settings to generate images."
                  : "Image generation isn’t set up yet."}
              </span>
            </div>
            <div class="lumen-strip-actions">
              <button
                type="button"
                class="primary small"
                disabled={busy}
                onclick={() => (onOpenImageSettings ?? onOpenSettings)?.()}
              >
                Set up in Settings…
              </button>
              <button
                type="button"
                class="lumen-icon-btn"
                onclick={closeLumen}
                disabled={busy}
                aria-label="Close image mode"
                title="Exit image mode"
              >
                <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" aria-hidden="true">
                  <path d="M4.5 4.5l7 7M11.5 4.5l-7 7" />
                </svg>
              </button>
            </div>
          </div>
        {:else}
          <div class="lumen-controls-row">
            <div class="lumen-controls-fields">
              <span class="lumen-mode-pill">Image</span>
              <select
                class="lumen-pill-select"
                aria-label="Image model"
                bind:value={lumenModel}
                disabled={busy || !lumenStatus.models.length}
              >
                {#each lumenStatus.models as model (model.alias)}
                  <option value={model.alias}>{model.alias}</option>
                {/each}
              </select>
              <select
                class="lumen-pill-select"
                aria-label="Image dimensions"
                bind:value={lumenSize}
                disabled={busy}
              >
                <option value="512x512">512 × 512</option>
                <option value="768x768">768 × 768</option>
                <option value="1024x1024">1024 × 1024</option>
                <option value="1024x768">1024 × 768 · Landscape</option>
                <option value="768x1024">768 × 1024 · Portrait</option>
                <option value="1024x576">1024 × 576 · Wide</option>
                <option value="576x1024">576 × 1024 · Tall</option>
                {#if !["512x512", "768x768", "1024x1024", "1024x768", "768x1024", "1024x576", "576x1024"].includes(lumenSize)}
                  <option value={lumenSize}>{lumenSize.replace("x", " × ")} · Custom</option>
                {/if}
              </select>
              <select
                class="lumen-pill-select"
                aria-label="Image execution route"
                bind:value={lumenExecution}
                disabled={busy || localOnly}
              >
                <option value="auto">Auto</option>
                <option value="local">Local Only</option>
                <option value="distributed">Trusted Circle</option>
              </select>
              <input
                class="lumen-seed-input"
                type="text"
                inputmode="numeric"
                maxlength="10"
                aria-label="Seed"
                placeholder="Seed: Auto"
                bind:value={lumenSeed}
                disabled={busy}
              />
              {#if lumenCanEdit}
                <button
                  type="button"
                  class="lumen-pill-btn"
                  disabled={busy}
                  onclick={async () => {
                    try {
                      lumenReference = (await lumenApi.pickReference()) ?? lumenReference;
                      if (lumenReference && !imageCommand) draft = "/image ";
                    } catch (e) {
                      error = String(e);
                    }
                  }}
                >
                  {lumenReference ? "Change PNG…" : "Reference PNG…"}
                </button>
              {/if}
            </div>

            <div class="lumen-strip-actions">
              <button
                type="button"
                class="lumen-icon-btn"
                onclick={() => (onOpenImageSettings ?? onOpenSettings)?.()}
                disabled={busy}
                aria-label="Image settings"
                title="Image Settings…"
              >
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <circle cx="12" cy="12" r="3" />
                  <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1Z" />
                </svg>
              </button>
              <button
                type="button"
                class="lumen-icon-btn"
                onclick={closeLumen}
                disabled={busy}
                aria-label="Close image mode"
                title="Exit image mode"
              >
                <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" aria-hidden="true">
                  <path d="M4.5 4.5l7 7M11.5 4.5l-7 7" />
                </svg>
              </button>
            </div>
          </div>

          {#if lumenDistributedUnsupported}
            <div class="lumen-strip-hint">
              Distributed slicing currently supports Qwen Image 2.1 Turbo. Choose Local Only for this model.
            </div>
          {/if}

          {#if lumenReference}
            <div class="lumen-ref-strip">
              <img src={lumenReference} alt="Reference artwork" class="lumen-reference" />
              <span class="lumen-ref-copy">
                {lumenCanEdit ? "Editing reference PNG with FLUX.3 Klein" : "Select a FLUX.3 Klein model to edit this reference"}
              </span>
              <button
                type="button"
                class="lumen-pill-btn ghost"
                disabled={busy}
                onclick={() => (lumenReference = null)}
              >
                Remove
              </button>
            </div>
          {/if}
        {/if}
      </div>
    {/if}
    {#if publicPoolChat}
      <div class="public-pool-notice" role="note">
        <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <circle cx="8" cy="8" r="5.75" />
          <path d="M2.25 8h11.5M8 2.25c1.6 1.6 2.4 3.5 2.4 5.75S9.6 12.15 8 13.75M8 2.25C6.4 3.85 5.6 5.75 5.6 8s.8 4.15 2.4 5.75" />
        </svg>
        <span>
          <strong>{PUBLIC_POOL_DISCLOSURE}</strong>
          <span class="public-pool-notice-sub">Tools are off for this chat.</span>
        </span>
      </div>
    {/if}
    {#if publicPoolLock}
      <div class="vision-switch-banner" role="status">
        <span>{publicPoolLock}</span>
        <button type="button" class="primary small" onclick={startNewChat} disabled={threadSwitchBlocked}>New chat</button>
      </div>
    {/if}
    {#if compacting || contextNotice}
      <div class="context-notice" role="status">
        <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M2.5 2.5 6.5 6.5M6.5 3v3.5H3M13.5 13.5l-4-4M9.5 13V9.5H13" />
        </svg>
        <span>
          {compacting
            ? `Summarizing earlier turns with ${formatShortModelName(selectedModel)}…`
            : contextNotice}
        </span>
        {#if !compacting}
          <button type="button" class="context-notice-dismiss" onclick={() => (contextNotice = null)} aria-label="Dismiss notice">
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" aria-hidden="true">
              <path d="M4.5 4.5l7 7M11.5 4.5l-7 7" />
            </svg>
          </button>
        {/if}
      </div>
    {/if}
    {#if pendingImages.length > 0 && !selectedSupportsVision}
      <div class="vision-switch-banner" role="status">
        <span>
          {#if firstVisionModel}
            <strong>{selectedModel || "Current model"}</strong> is text-only. Switch to a Vision model to analyze images.
          {:else}
            <strong>{selectedModel || "Current model"}</strong> is text-only, and no Vision model is available.
          {/if}
        </span>
        {#if firstVisionModel}
          <button
            type="button"
            class="primary small"
            onclick={() => {
              selectAndActivateModel(firstVisionModel);
            }}
            disabled={busy}
          >
            Switch to {firstVisionModel}
          </button>
        {/if}
      </div>
    {/if}

    {#if pendingImages.length > 0}
      <div class="pending-images" aria-label="Images ready to send">
        {#each pendingImages as img (img.id)}
          <div class="pending-thumb">
            <button
              type="button"
              class="pending-thumb-preview"
              onclick={() => (lightboxImage = img.dataUrl)}
              title={`${img.name}${img.width ? ` (${img.width}×${img.height}, ~${img.kb} KB)` : ""}`}
            >
              <img src={img.dataUrl} alt={img.name} />
            </button>
            <div class="pending-thumb-meta">
              <span class="truncate">{img.name}</span>
              <span class="pending-thumb-size">
                {img.width ? `${img.width}×${img.height} · ` : ""}~{img.kb} KB
              </span>
            </div>
            <button
              type="button"
              class="pending-remove"
              onclick={() => removePendingImage(img.id)}
              aria-label={`Remove ${img.name}`}
              disabled={busy}
            >
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
                <path d="M4.5 4.5l7 7M11.5 4.5l-7 7" />
              </svg>
            </button>
          </div>
        {/each}
      </div>
    {/if}

    {#if pendingFiles.length > 0}
      {#if fileAttachBlocked}
        <div class="vision-switch-banner" role="status">
          <span>{fileAttachBlocked} Remove the audio and PDF files to send.</span>
        </div>
      {/if}
      <div class="pending-files" aria-label="Audio and PDF files ready to send">
        {#each pendingFiles as file (file.id)}
          <div class="file-pill" title={fileSummary(file)}>
            {@render fileIcon(file.mime)}
            <span class="file-pill-name truncate">{file.name}</span>
            <span class="file-pill-size">{formatBytes(file.byte_len)}</span>
            <button
              type="button"
              class="file-pill-remove"
              onclick={() => removePendingFile(file.id)}
              aria-label={`Remove ${file.name}`}
              disabled={busy}
            >
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
                <path d="M4.5 4.5l7 7M11.5 4.5l-7 7" />
              </svg>
            </button>
          </div>
        {/each}
      </div>
    {/if}

    {#if pendingMcpContext.length > 0 || mcpLoading}
      <div class="pending-files" aria-label="MCP resources and prompts ready to send">
        {#each pendingMcpContext as item (item.id)}
          <div
            class="file-pill"
            title={`${item.kind === "prompt" ? "MCP prompt" : "MCP resource"} from ${item.serverName}${item.kind === "resource" ? ` · ${item.ref}` : ""}${item.truncated ? " · truncated to 64 KiB" : ""}`}
          >
            {@render mcpIcon(item.kind)}
            <span class="file-pill-name truncate">{item.label}</span>
            <span class="file-pill-size">{item.serverName} · {formatBytes(item.byteLen)}{item.truncated ? " · truncated" : ""}</span>
            <button
              type="button"
              class="file-pill-remove"
              onclick={() => removePendingMcpContext(item.id)}
              aria-label={`Remove ${item.label}`}
              disabled={busy}
            >
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
                <path d="M4.5 4.5l7 7M11.5 4.5l-7 7" />
              </svg>
            </button>
          </div>
        {/each}
        {#if mcpLoading}
          <div class="file-pill mcp-pill-loading" role="status">
            {@render mcpIcon("resource")}
            <span class="file-pill-name truncate">Fetching {mcpLoading}…</span>
            <button
              type="button"
              class="file-pill-remove"
              onclick={abandonMcpRead}
              aria-label={`Stop fetching ${mcpLoading}`}
            >
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
                <path d="M4.5 4.5l7 7M11.5 4.5l-7 7" />
              </svg>
            </button>
          </div>
        {/if}
      </div>
    {/if}

    {#if activeAgent}
      {@const activeDiv = getDivisionMeta(activeAgent.division)}
      <div class="agency-chip-bar" aria-label="Active specialist">
        <span class="agency-chip">
          <span
            class="agency-dot"
            style={activeDiv?.color ? `background:${activeDiv.color}` : undefined}
            aria-hidden="true"
          ></span>
          <span class="agency-chip-name">{activeAgent.name}</span>
          <span class="agency-chip-slug">${activeAgent.slug}</span>
          <button
            type="button"
            class="agency-chip-remove"
            onclick={() => {
              activeAgent = null;
              textareaEl?.focus();
            }}
            aria-label={`Remove ${activeAgent.name}`}
            title="Remove specialist"
            disabled={busy}
          >
            <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
              <path d="M4.5 4.5l7 7M11.5 4.5l-7 7" />
            </svg>
          </button>
        </span>
      </div>
    {/if}

    <div class="composer-main-row">
      <input
        bind:this={imageInputEl}
        type="file"
        accept={fileAttachBlocked
          ? "image/png,image/jpeg,image/webp,image/gif"
          : "image/png,image/jpeg,image/webp,image/gif,.wav,audio/wav,audio/x-wav,.pdf,application/pdf"}
        multiple
        class="hidden-file-input"
        onchange={handleFileInputChange}
      />

      <button
        type="button"
        class="tray-toggle-btn"
        class:open={composerExpanded}
        onclick={() => (composerExpanded = !composerExpanded)}
        aria-expanded={composerExpanded}
        aria-label={composerExpanded ? "Collapse composer controls" : "Expand composer controls"}
        title={composerExpanded ? "Hide model, tools & attachment controls" : "Show model, tools & attachment controls"}
      >
        <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M6 12.5l4-4 4 4" />
        </svg>
        {#if !composerExpanded && (activeToolCount > 0 || enabledSkills.length > 0 || localOnly || hasCustomSystemPrompt || lumenOpen || imageCommand || activeAgent !== null || pendingMcpContext.length > 0)}
          <span class="tray-active-dot" aria-hidden="true"></span>
        {/if}
      </button>

      <textarea
        bind:this={textareaEl}
        aria-label="Message"
        rows="1"
        placeholder={imageCommand ? "Describe the image…" : !networkReadiness.ready && networkReadiness.label
          ? networkReadiness.label
          : selectedModel
            ? selectedSupportsVision
              ? `Message ${formatShortModelName(selectedModel)}, type $ for an agent, or drop a screenshot…`
              : `Message ${formatShortModelName(selectedModel)} or type $ for an agent…`
            : "Select a model to start chatting…"}
        bind:value={draft}
        oninput={handleComposerInput}
        onkeydown={handleKeydown}
        onpaste={handlePaste}
        disabled={busy || (!imageCommand && !lumenOpen && (!selectedModel || !networkReadiness.ready))}
      ></textarea>

      <div class="composer-right">
        {#if showContextGauge}
          {#if contextUsage.level !== "normal" && (canCompact || compacting)}
            <button
              type="button"
              class="compact-chip"
              onclick={() => void compactConversation()}
              disabled={busy}
              aria-label={compacting ? "Compacting earlier turns" : "Compact earlier turns"}
              title={`Summarize earlier turns with the active model; the last ${KEEP_RECENT_TURNS} turns stay verbatim`}
            >
              <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="M2.5 2.5 6.5 6.5M6.5 3v3.5H3M13.5 13.5l-4-4M9.5 13V9.5H13" />
              </svg>
              <span>{compacting ? "Compacting…" : "Compact"}</span>
            </button>
          {/if}
          <button
            type="button"
            class="context-gauge"
            class:elevated={contextUsage.level === "elevated"}
            class:critical={contextUsage.level === "critical"}
            onclick={() => void openThreadInfoModal()}
            aria-label={`${contextGaugeLabel}. Show chat details.`}
            title={contextGaugeLabel}
          >
            <svg viewBox="0 0 20 20" fill="none" stroke-width="2" aria-hidden="true">
              <circle class="gauge-track" cx="10" cy="10" r="7.25" />
              <circle
                class="gauge-fill"
                cx="10"
                cy="10"
                r="7.25"
                pathLength="100"
                stroke-linecap="round"
                stroke-dasharray={`${Math.min(100, Math.max(contextUsage.percent, contextUsage.used > 0 ? 1 : 0))} 100`}
                transform="rotate(-90 10 10)"
              />
            </svg>
            <span class="gauge-label">{Math.min(999, contextUsage.percent)}%</span>
          </button>
        {/if}
        {#if busy}
          <button
            type="button"
            class="send-circle-btn stop-mode"
            onclick={stop}
            disabled={stopping}
            aria-label={stopping ? "Stopping reply" : "Stop generating"}
            title={stopping ? "Stopping…" : "Stop generating"}
          >
            <svg viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <rect x="5.5" y="5.5" width="9" height="9" rx="2" />
            </svg>
          </button>
        {:else if !imageCommand && !networkReadiness.ready && networkReadiness.cancellable}
          <button
            type="button"
            class="send-circle-btn stop-mode"
            onclick={cancelActivation}
            disabled={cancellingActivation}
            aria-label={cancellingActivation ? "Cancelling model load" : "Cancel model load"}
            title={cancellingActivation ? "Cancelling…" : "Cancel model load"}
          >
            <svg viewBox="0 0 20 20" fill="currentColor" aria-hidden="true">
              <rect x="5.5" y="5.5" width="9" height="9" rx="2" />
            </svg>
          </button>
        {:else}
          <button
            type="button"
            class="send-circle-btn"
            class:ready={canSend}
            onclick={send}
            disabled={!canSend}
            aria-label={imageCommand ? "Generate image" : compactCommand ? "Compact earlier turns" : "Send message"}
            title={imageCommand ? "Generate image (Enter)" : compactCommand ? "Compact earlier turns (Enter)" : "Send message (Enter)"}
          >
            <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M10 15.5V4.5M5.5 9l4.5-4.5L14.5 9" />
            </svg>
          </button>
        {/if}
      </div>
    </div>

    {#if composerExpanded}
      <div class="composer-tray" aria-label="Composer controls">
        <div class="tray-left">
          <button
            type="button"
            class="tray-icon-btn"
            onclick={() => imageInputEl?.click()}
            disabled={busy ||
              !selectedModel ||
              (pendingImages.length >= MAX_PENDING_IMAGES && (fileAttachBlocked !== null || pendingFiles.length >= MAX_PENDING_FILES))}
            title={fileAttachBlocked
              ? selectedSupportsVision
                ? "Attach image (PNG, JPEG, WebP, GIF · or drag-and-drop / Cmd+V)"
                : "Attach image (requires a Vision model)"
              : `Attach an image, WAV audio or PDF (or drag-and-drop)${selectedSupportsVision ? "" : " · images need a Vision model"}`}
            aria-label={fileAttachBlocked ? "Attach image" : "Attach file"}
          >
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="m21.44 11.05-9.19 9.19a6 6 0 0 1-8.49-8.49l8.57-8.57A4 4 0 1 1 18 8.84l-8.59 8.57a2 2 0 0 1-2.83-2.83l8.49-8.48" />
            </svg>
          </button>

          {#if !effectiveTorLocked}
            <button
              type="button"
              class="tray-icon-btn"
              class:active={lumenOpen || imageCommand}
              onclick={openLumen}
              disabled={busy}
              aria-pressed={lumenOpen || imageCommand}
              title={lumenOpen || imageCommand
                ? "Exit Image Generation mode"
                : "Generate Image (/image)"}
              aria-label="Generate Image"
            >
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <rect x="3" y="3" width="18" height="18" rx="3" />
                <circle cx="8.5" cy="8.5" r="1.5" />
                <path d="m21 15-5-5L5 21" />
              </svg>
            </button>
          {/if}

          <button
            type="button"
            class="tray-icon-btn"
            class:active={activeAgent !== null || agentMenuOpen}
            onclick={openAgentPickerFromTray}
            disabled={busy}
            aria-haspopup="listbox"
            aria-expanded={agentMenuOpen}
            title={activeAgent
              ? `Active specialist: ${activeAgent.name} ($${activeAgent.slug}) · Click to switch`
              : "Specialists ($agent · Agency Agents)"}
            aria-label="Specialists"
          >
            <span class="tray-dollar-glyph" aria-hidden="true">$</span>
          </button>

          {#if mcpContextAllowed(mcpGate) && mcpSourceCount > 0}
            <button
              type="button"
              class="tray-icon-btn"
              class:active={mcpMenuOpen || mcpForm !== null || pendingMcpContext.length > 0}
              onclick={toggleMcpPicker}
              disabled={busy}
              aria-haspopup="dialog"
              aria-expanded={mcpMenuOpen || mcpForm !== null}
              title={`MCP resources & prompts (${mcpSourceCount}) · attach context or type / for prompts`}
              aria-label="MCP resources and prompts"
            >
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <ellipse cx="12" cy="5.5" rx="7.5" ry="2.75" />
                <path d="M4.5 5.5v13c0 1.52 3.36 2.75 7.5 2.75s7.5-1.23 7.5-2.75v-13M4.5 12c0 1.52 3.36 2.75 7.5 2.75s7.5-1.23 7.5-2.75" />
              </svg>
              {#if pendingMcpContext.length > 0}
                <span class="tray-badge">{pendingMcpContext.length}</span>
              {/if}
            </button>
          {/if}

          <button
            type="button"
            class="tray-icon-btn"
            class:active={activeToolCount > 0 || enabledSkills.length > 0}
            onclick={() => openToolsModal("builtins")}
            title={`Tools & Skills${activeToolCount + enabledSkills.length > 0 ? ` (${activeToolCount + enabledSkills.length} active)` : ""}`}
            aria-label="Tools and Skills"
          >
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M14.7 6.3a1 1 0 0 0 0 1.4l1.6 1.6a1 1 0 0 0 1.4 0l3.77-3.77a6 6 0 0 1-7.94 7.94l-6.91 6.91a2.12 2.12 0 0 1-3-3l6.91-6.91a6 6 0 0 1 7.94-7.94l-3.76 3.76Z" />
            </svg>
            {#if activeToolCount + enabledSkills.length > 0}
              <span class="tray-badge">{activeToolCount + enabledSkills.length}</span>
            {/if}
          </button>

          <button
            type="button"
            class="tray-icon-btn"
            class:active={hasCustomSystemPrompt}
            onclick={() => openToolsModal("prompt")}
            title={hasCustomSystemPrompt
              ? "System Prompt (custom instructions active)"
              : "System Prompt (configure custom instructions)"}
            aria-label="System Prompt"
          >
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M4 6h16M4 12h11M4 18h7" />
            </svg>
            {#if hasCustomSystemPrompt}
              <span class="tray-dot-indicator" aria-hidden="true"></span>
            {/if}
          </button>

          {#if !consumerMode}
            <button
              type="button"
              class="tray-icon-btn"
              class:active={localOnly}
              onclick={() => (localOnly = !localOnly)}
              disabled={busy}
              aria-pressed={localOnly}
              title={localOnly
                ? "Local Only: ON — inference pinned strictly to this device"
                : "Local Only: OFF — click to pin inference to this device"}
              aria-label="Toggle Local Only"
            >
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <rect x="3" y="4" width="18" height="12" rx="2" />
                <path d="M2 20h20" />
              </svg>
            </button>
          {/if}
        </div>

        <div class="tray-right">
          <label
            class="inline-model-picker"
            class:loading={Boolean(activatingModel && activatingModel === selectedModel)}
            title={activatingModel && activatingModel === selectedModel
              ? `Loading ${selectedModel} on cluster…`
              : selectedModel
                ? `Model: ${selectedModel}${selectedSupportsVision ? " (Vision)" : ""}`
                : "Select model"}
          >
            {#if activatingModel && activatingModel === selectedModel}
              <span class="model-loading-dot" aria-hidden="true"></span>
            {:else if selectedSupportsVision}
              <span class="model-vision-dot" aria-hidden="true"></span>
            {/if}
            <span class="inline-model-label truncate">{formatShortModelName(selectedModel)}</span>
            <svg class="model-chevron" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="m4.5 6.5 3.5 3.5 3.5-3.5" />
            </svg>
            <select
              bind:value={selectedModel}
              onchange={() => scheduleModelActivation(selectedModel)}
              disabled={busy || models.length === 0}
              aria-label="Model"
            >
              {#if models.length === 0}
                <option value="">No models available</option>
              {:else}
                {#each models as model}
                  <option value={model}>{model}{visionSet.has(model) ? " · Vision" : ""}</option>
                {/each}
              {/if}
            </select>
          </label>

          {#each enabledSkills.slice(0, 2) as skill (skill.id)}
            <button
              type="button"
              class="tray-status-chip skill"
              onclick={() => openToolsModal("skills")}
              title={`Active skill: ${skill.name}`}
            >
              /{skill.trigger}
            </button>
          {/each}

          {#if selectedSupportsVision}
            <span
              class="tray-status-icon vision"
              title="Vision active · drag-drop, paste, or attach PNG, JPEG, WebP, or GIF"
              aria-label="Vision active"
            >
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <rect x="3" y="3" width="18" height="18" rx="3" />
                <circle cx="8.5" cy="8.5" r="1.5" />
                <path d="m21 15-5-5L5 21" />
              </svg>
            </span>
          {:else if firstVisionModel}
            <button
              type="button"
              class="tray-status-icon muted"
              onclick={() => selectAndActivateModel(firstVisionModel)}
              disabled={busy}
              title={`Vision off · click to switch to ${firstVisionModel}`}
              aria-label={`Switch to ${firstVisionModel} for Vision`}
            >
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <rect x="3" y="3" width="18" height="18" rx="3" />
                <circle cx="8.5" cy="8.5" r="1.5" />
                <path d="m21 15-5-5L5 21" />
              </svg>
            </button>
          {/if}

          {#if activeShardBanner && compactShardLabel}
            <span class="tray-status-icon sharded" title={activeShardBanner} aria-label={activeShardBanner}>
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="m3.75 13.5 10.5-11.25L12 10.5h8.25L9.75 21.75 12 13.5H3.75Z" />
              </svg>
            </span>
          {/if}
        </div>
      </div>
    {/if}
  </div>
  </div>
{/snippet}

<section class="chat-shell" class:bare={bare}>
  {#if historyOpen}
    <aside class="history-sidebar" aria-label="Chats and folders">
      <div class="history-top">
        <div class="history-title-row">
          <strong class="sidebar-heading">Chats</strong>
          <div class="sidebar-menu-wrap" bind:this={sidebarMenuEl}>
            <button
              type="button"
              class="sidebar-menu-btn"
              class:open={showSidebarMenu}
              onclick={() => (showSidebarMenu = !showSidebarMenu)}
              aria-haspopup="menu"
              aria-expanded={showSidebarMenu}
              aria-label="Chat sidebar menu"
              title="Sidebar menu"
            >
              <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
                <path d="M3.5 5.5h13M3.5 10h13M3.5 14.5h13" />
              </svg>
            </button>
            {#if showSidebarMenu}
              <div class="sidebar-menu-popover" role="menu" aria-label="Chat actions">
                <button
                  type="button"
                  class="sidebar-menu-item"
                  role="menuitem"
                  disabled={threadSwitchBlocked}
                  onclick={() => {
                    showSidebarMenu = false;
                    startNewChat();
                    requestAnimationFrame(() => textareaEl?.focus());
                  }}
                >
                  <span>New Chat</span>
                  <span class="sidebar-menu-kbd">⌘N</span>
                </button>
                {#if !effectiveTorLocked}
                  <button
                    type="button"
                    class="sidebar-menu-item"
                    role="menuitem"
                    onclick={() => {
                      showSidebarMenu = false;
                      creatingFolder = true;
                      newFolderDraft = "";
                    }}
                  >
                    <span>New Folder</span>
                  </button>
                  <button
                    type="button"
                    class="sidebar-menu-item"
                    role="menuitem"
                    onclick={() => {
                      showSidebarMenu = false;
                      requestAnimationFrame(() => searchInputEl?.focus());
                    }}
                  >
                    <span>Search Chats</span>
                    <span class="sidebar-menu-kbd">⌘K</span>
                  </button>
                {/if}
                {#if messages.length > 0}
                  <button
                    type="button"
                    class="sidebar-menu-item"
                    role="menuitem"
                    onclick={() => {
                      showSidebarMenu = false;
                      void openThreadInfoModal();
                    }}
                  >
                    <span>Current Chat Info…</span>
                  </button>
                {/if}
                <div class="sidebar-menu-sep" role="separator"></div>
                <button
                  type="button"
                  class="sidebar-menu-item"
                  role="menuitem"
                  onclick={() => {
                    showSidebarMenu = false;
                    setHistoryOpen(false);
                  }}
                >
                  <span>Hide Sidebar</span>
                  <span class="sidebar-menu-kbd">⌘\</span>
                </button>
              </div>
            {/if}
          </div>
        </div>

        {#if effectiveTorLocked}
          <div class="history-tor-note">
            Tor / TailsOS mode: chats stay strictly in RAM and are never written to disk.
          </div>
        {:else}
          <div class="search-wrap">
            <svg class="search-ico" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" aria-hidden="true">
              <circle cx="8.75" cy="8.75" r="5.25" />
              <path d="m16.5 16.5-3.6-3.6" />
            </svg>
            <input
              bind:this={searchInputEl}
              type="search"
              class="history-search"
              placeholder="Search chats…"
              value={searchQuery}
              oninput={(e) => handleSearchInput(e.currentTarget.value)}
            />
          </div>
        {/if}
      </div>

      {#if !effectiveTorLocked}
        <div class="folders-section" aria-label="Chat folders">
          <div class="folders-head">
            <span class="folders-label">Folders</span>
            <button
              type="button"
              class="folder-add-btn"
              onclick={() => {
                creatingFolder = !creatingFolder;
                newFolderDraft = "";
              }}
              title="Create a chat folder"
            >
              + New
            </button>
          </div>

          {#if creatingFolder}
            <div class="folder-create-row">
              <input
                class="folder-input"
                placeholder="Folder name…"
                bind:value={newFolderDraft}
                maxlength="48"
                onkeydown={(e) => {
                  if (e.key === "Enter") void submitNewFolder();
                  if (e.key === "Escape") {
                    creatingFolder = false;
                    newFolderDraft = "";
                  }
                }}
              />
              <button type="button" class="primary small" onclick={() => void submitNewFolder()}>
                Add
              </button>
            </div>
          {/if}

          <div class="folder-list">
            <button
              type="button"
              class="folder-row"
              class:active={selectedFolder === "__all__"}
              onclick={() => (selectedFolder = "__all__")}
            >
              <svg class="folder-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="M8.625 12a.375.375 0 1 1-.75 0 .375.375 0 0 1 .75 0Zm0 0H8.25m4.125 0a.375.375 0 1 1-.75 0 .375.375 0 0 1 .75 0Zm0 0H12m4.125 0a.375.375 0 1 1-.75 0 .375.375 0 0 1 .75 0Zm0 0h-.375M21 12c0 4.556-4.03 8.25-9 8.25a9.764 9.764 0 0 1-2.555-.337A5.972 5.972 0 0 1 5.41 20.97a5.969 5.969 0 0 1-.474-.065 4.48 4.48 0 0 0 .978-2.025c.09-.457-.133-.901-.467-1.226C3.93 16.178 3 14.189 3 12c0-4.556 4.03-8.25 9-8.25s9 3.694 9 8.25Z" />
              </svg>
              <span class="truncate">All Chats</span>
              <span class="folder-count">{threads.length}</span>
            </button>

            {#if folders.length > 0}
              <!-- svelte-ignore a11y_no_static_element_interactions -->
              <div
                class="folder-row-wrap"
                class:drop-target={dragOverFolder === "__unfiled__"}
                ondragover={(e) => handleFolderDragOver(e, "__unfiled__")}
                ondragleave={() => {
                  if (dragOverFolder === "__unfiled__") dragOverFolder = null;
                }}
                ondrop={(e) => handleFolderDrop(e, null)}
              >
                <button
                  type="button"
                  class="folder-row"
                  class:active={selectedFolder === "__unfiled__"}
                  onclick={() => (selectedFolder = "__unfiled__")}
                >
                  <svg class="folder-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <path d="M2.25 13.5h3.86a2.25 2.25 0 0 1 2.012 1.244l.256.512a2.25 2.25 0 0 0 2.013 1.244h3.218a2.25 2.25 0 0 0 2.013-1.244l.256-.512a2.25 2.25 0 0 1 2.013-1.244h3.859m-19.5.338V18a2.25 2.25 0 0 0 2.25 2.25h15A2.25 2.25 0 0 0 21.75 18v-4.162c0-.224-.034-.447-.1-.661L19.24 5.338a2.25 2.25 0 0 0-2.15-1.588H6.911a2.25 2.25 0 0 0-2.15 1.588L2.35 13.177a2.25 2.25 0 0 0-.1.661Z" />
                  </svg>
                  <span class="truncate">Unfiled</span>
                  <span class="folder-count">{unfiledCount}</span>
                </button>
              </div>
            {/if}

            {#each folders as folder (folder)}
              <!-- svelte-ignore a11y_no_static_element_interactions -->
              <div
                class="folder-row-wrap"
                class:drop-target={dragOverFolder === folder}
                ondragover={(e) => handleFolderDragOver(e, folder)}
                ondragleave={() => {
                  if (dragOverFolder === folder) dragOverFolder = null;
                }}
                ondrop={(e) => handleFolderDrop(e, folder)}
              >
                {#if renamingFolder === folder}
                  <input
                    class="rename-input"
                    bind:value={renameFolderDraft}
                    maxlength="48"
                    onkeydown={(e) => {
                      if (e.key === "Enter") void commitRenameFolder(folder);
                      if (e.key === "Escape") renamingFolder = null;
                    }}
                    onblur={() => void commitRenameFolder(folder)}
                  />
                {:else}
                  <button
                    type="button"
                    class="folder-row"
                    class:active={selectedFolder === folder}
                    onclick={() => (selectedFolder = folder)}
                  >
                    <svg class="folder-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                      <path d="M2.25 12.75V12A2.25 2.25 0 0 1 4.5 9.75h15A2.25 2.25 0 0 1 21.75 12v.75m-8.69-6.44-2.12-2.12a1.5 1.5 0 0 0-1.061-.44H4.5A2.25 2.25 0 0 0 2.25 6v12a2.25 2.25 0 0 0 2.25 2.25h15A2.25 2.25 0 0 0 21.75 18V9a2.25 2.25 0 0 0-2.25-2.25h-5.379a1.5 1.5 0 0 1-1.06-.44Z" />
                    </svg>
                    <span class="truncate">{folder}</span>
                    <span class="folder-count">{folderThreadCount(folder)}</span>
                  </button>
                  <div class="folder-actions">
                    <button
                      type="button"
                      class="icon-btn"
                      title="Rename folder"
                      aria-label={`Rename folder ${folder}`}
                      onclick={() => {
                        renamingFolder = folder;
                        renameFolderDraft = folder;
                      }}
                    >
                      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                        <path d="M11.3 2.7a1.5 1.5 0 0 1 2.1 2.1L5.8 12.4 2.5 13.5l1.1-3.3 7.7-7.5Z" />
                      </svg>
                    </button>
                    <button
                      type="button"
                      class="icon-btn danger"
                      title="Delete folder (keeps chats)"
                      aria-label={`Delete folder ${folder}`}
                      onclick={() => void removeFolder(folder)}
                    >
                      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" aria-hidden="true">
                        <path d="M4.5 4.5l7 7M11.5 4.5l-7 7" />
                      </svg>
                    </button>
                  </div>
                {/if}
              </div>
            {/each}
          </div>
        </div>
      {/if}

      <div class="history-list" role="list">
        {#each groupedThreads as group (group.id)}
          {@const isCollapsed = Boolean(collapsedGroups[group.id])}
          <button
            type="button"
            class="thread-group-toggle"
            class:collapsed={isCollapsed}
            aria-expanded={!isCollapsed}
            onclick={() => toggleGroupCollapsed(group.id)}
          >
            <span>{group.label}</span>
            <svg class="group-chev" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M4.5 6.25 8 9.75l3.5-3.5" />
            </svg>
          </button>
          {#if !isCollapsed}
            {#each group.items as thread (thread.id)}
              {@const isMenuOpen = openThreadMenu?.thread.id === thread.id}
              {@const isStreamingThread = busy && thread.id === currentThreadId}
              <div
                class="thread-item"
                class:active={thread.id === currentThreadId}
                class:menu-open={isMenuOpen}
                class:dragging-thread={draggedThreadId === thread.id}
                draggable={!effectiveTorLocked && renamingThreadId !== thread.id}
                ondragstart={(e) => handleThreadDragStart(e, thread.id)}
                ondragend={handleThreadDragEnd}
                role="listitem"
              >
                {#if renamingThreadId === thread.id}
                  <input
                    class="rename-input"
                    bind:value={renameDraft}
                    onkeydown={(e) => {
                      if (e.key === "Enter") void commitRename(thread.id);
                      if (e.key === "Escape") renamingThreadId = null;
                    }}
                    onblur={() => void commitRename(thread.id)}
                  />
                {:else}
                  <button
                    type="button"
                    class="thread-main"
                    onclick={() => openThread(thread.id)}
                    disabled={threadSwitchBlocked}
                    title={thread.title}
                  >
                    <span class="thread-title truncate">{thread.title}</span>
                    {#if thread.match_snippet}
                      <span class="thread-snippet">{thread.match_snippet}</span>
                    {/if}
                  </button>
                  <div class="thread-trailing">
                    {#if isStreamingThread}
                      <span class="thread-live-dot" title="Generating reply"></span>
                    {/if}
                    <div class="thread-actions">
                      <button
                        type="button"
                        class="thread-act-btn"
                        class:pinned={thread.pinned}
                        title={thread.pinned ? "Unpin" : "Pin"}
                        aria-label={thread.pinned ? "Unpin chat" : "Pin chat"}
                        onclick={(e) => {
                          e.stopPropagation();
                          void togglePinThread(thread);
                        }}
                      >
                        <svg viewBox="0 0 16 16" fill={thread.pinned ? "currentColor" : "none"} stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                          <path d="M9.8 2.2 13.8 6.2 12 8l-1.3-.3-2.5 2.5.4 2.1-1.3 1.3-2.4-2.4-2.7 2.7M4.9 11.1 2.5 8.7l1.3-1.3 2.1.4 2.5-2.5L8 4l1.8-1.8Z" />
                        </svg>
                      </button>
                      <button
                        type="button"
                        class="thread-act-btn"
                        class:active={isMenuOpen}
                        title="More options"
                        aria-label={`More options for ${thread.title}`}
                        aria-haspopup="menu"
                        aria-expanded={isMenuOpen}
                        onclick={(e) => openThreadContextMenu(e, thread)}
                      >
                        <svg viewBox="0 0 16 16" fill="currentColor" aria-hidden="true">
                          <circle cx="3.2" cy="8" r="1.15" />
                          <circle cx="8" cy="8" r="1.15" />
                          <circle cx="12.8" cy="8" r="1.15" />
                        </svg>
                      </button>
                    </div>
                  </div>
                {/if}
              </div>
            {/each}
          {/if}
        {:else}
          <div class="history-empty">
            {#if effectiveTorLocked}
              RAM-only session active.
            {:else if searchQuery.trim()}
              No saved chats match "{searchQuery.trim()}".
            {:else if selectedFolder !== "__all__" && selectedFolder !== "__unfiled__"}
              No chats in <strong>{selectedFolder}</strong> yet.
            {:else if historyConfig.enabled}
              Saved conversations appear here automatically.
            {:else}
              Enable <strong>Save chats locally</strong> in
              {#if onOpenSettings}
                <button type="button" class="inline-link-btn" onclick={onOpenSettings}>Settings</button>
              {:else}
                <strong>Settings</strong>
              {/if}
              to keep searchable history &amp; folders.
            {/if}
          </div>
        {/each}
      </div>
    </aside>
  {/if}

  <!-- svelte-ignore a11y_no_static_element_interactions -->
  <div
    class="chat-panel"
    class:bare={bare}
    class:consumer={consumerMode}
    class:dragging={isDragging}
    aria-label="LUCID chat"
    ondragenter={handleDragEnter}
    ondragover={handleDragOver}
    ondragleave={handleDragLeave}
    ondrop={handleDrop}
  >
    {#if isDragging}
      <div class="drop-overlay" aria-hidden="true">
        <div class="drop-card">
          <svg class="drop-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
            <rect x="3" y="3" width="18" height="18" rx="3" />
            <circle cx="8.5" cy="8.5" r="1.5" />
            <path d="m21 15-5-5L5 21" />
          </svg>
          <strong>{fileAttachBlocked ? "Drop screenshot or image to analyze" : "Drop an image, WAV audio or PDF"}</strong>
          <span>
            {#if !fileAttachBlocked}
              WAV and PDF files up to 25 MiB go to LUCID Mesh tools · images need a Vision model
            {:else if selectedSupportsVision}
              PNG, JPEG, WebP, or GIF · auto-sized for {selectedModel}
            {:else if firstVisionModel}
              PNG, JPEG, WebP, or GIF · switch to {firstVisionModel} with one click
            {:else}
              PNG, JPEG, WebP, or GIF · requires a Vision model with an mmproj projector
            {/if}
          </span>
        </div>
      </div>
    {/if}

    <header class="chat-topbar" class:has-messages={messages.length > 0}>
      <div class="topbar-left">
        <div class="topbar-cluster">
          <button
            type="button"
            class="topbar-icon-btn"
            class:active={historyOpen}
            onclick={() => {
              setHistoryOpen(!historyOpen);
            }}
            title={historyOpen ? "Hide sidebar (Cmd+\\)" : "Show sidebar (Cmd+\\)"}
            aria-label={historyOpen ? "Hide sidebar" : "Show sidebar"}
          >
            <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <rect x="2.5" y="3.5" width="15" height="13" rx="2" />
              <path d="M7.5 3.5v13" />
            </svg>
          </button>

          <button
            type="button"
            class="topbar-icon-btn"
            onclick={() => {
              startNewChat();
              requestAnimationFrame(() => textareaEl?.focus());
            }}
            disabled={threadSwitchBlocked || (messages.length === 0 && !draft)}
            title="New chat (Cmd+N)"
            aria-label="New chat"
          >
            <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M12.5 3.5h-7a2 2 0 0 0-2 2v9a2 2 0 0 0 2 2h9a2 2 0 0 0 2-2v-7" />
              <path d="M15.3 2.7a1.5 1.5 0 0 1 2.1 2.1L10.5 11.7 7.5 12.5l.8-3 7-6.8Z" />
            </svg>
          </button>
        </div>

        <span class="topbar-thread-title truncate">
          {currentThreadTitle || "New Chat"}
        </span>

        {#if currentThreadFolder}
          <span class="folder-pill" title={`Filed in folder "${currentThreadFolder}"`}>
            {currentThreadFolder}
          </span>
        {/if}
      </div>

      <div class="topbar-right">
        {#if showMeshPill}
          <div class="mesh-wrap" bind:this={meshMenuEl}>
            <button
              type="button"
              class="mesh-pill"
              class:open={meshPopoverOpen}
              class:idle={meshSummary.count === 0}
              onclick={toggleMeshPopover}
              aria-haspopup="dialog"
              aria-expanded={meshPopoverOpen}
              aria-label={meshSummary.paused
                ? "LUCID Mesh paused: Public Pool chats can't use Mesh tools"
                : `LUCID Mesh: ${meshSummary.count} ${meshSummary.count === 1 ? "capability" : "capabilities"} available to this chat`}
              title={meshSummary.paused ? "Mesh tools are off in Public Pool chats" : "Capabilities this chat can use"}
            >
              <span class="mesh-dot" aria-hidden="true"></span>
              {#if meshSummary.paused}
                <span>Mesh paused on Public Pool</span>
              {:else}
                <span>Mesh · {meshSummary.count} {meshSummary.count === 1 ? "capability" : "capabilities"}</span>
              {/if}
            </button>
            {#if meshPopoverOpen}
              <div class="mesh-popover" role="dialog" aria-label="LUCID Mesh capabilities">
                <div class="mesh-popover-head">
                  <div class="mesh-popover-title">
                    <strong>LUCID Mesh</strong>
                    <span>What this chat can use right now</span>
                  </div>
                  <button
                    type="button"
                    class="mesh-refresh"
                    onclick={refreshMesh}
                    disabled={meshRefreshing}
                    aria-label="Refresh capabilities"
                  >
                    <svg class:spinning={meshRefreshing} viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                      <path d="M13.25 8a5.25 5.25 0 1 1-1.54-3.71" />
                      <path d="M13.25 2.75v2.5h-2.5" />
                    </svg>
                    <span>{meshRefreshing ? "Refreshing…" : "Refresh"}</span>
                  </button>
                </div>
                {#each meshSummary.groups as group (group.route)}
                  <section class="mesh-group" aria-label={group.label}>
                    <div class="mesh-group-title">
                      {group.label}{#if group.route === "public-pool"}<span class="mesh-group-hint">{" · asks before each use"}</span>{/if}
                    </div>
                    <ul class="mesh-list">
                      {#each group.items as item (item.capability_id)}
                        <li class="mesh-row">
                          <span class="mesh-row-label">{item.label}</span>
                          <span class="mesh-row-provider truncate" title={item.providers.join(", ")}>{item.providers.join(", ")}</span>
                        </li>
                      {/each}
                    </ul>
                  </section>
                {:else}
                  {#if !meshSummary.paused}
                    <p class="mesh-note">No capabilities are available to this chat.</p>
                  {/if}
                {/each}
                {#if meshSummary.hiddenByLocalOnly > 0}
                  <p class="mesh-note">
                    Local Only hides {meshSummary.hiddenByLocalOnly}
                    {meshSummary.hiddenByLocalOnly === 1 ? "capability" : "capabilities"} on other devices.
                  </p>
                {/if}
                {#if meshSummary.paused}
                  <p class="mesh-note">Public Pool chats can't use Mesh tools. Start a new chat with a private model to use them.</p>
                {/if}
              </div>
            {/if}
          </div>
        {/if}

        {#if messages.length > 0}
          <button
            type="button"
            class="topbar-icon-btn"
            onclick={copyTranscript}
            disabled={busy}
            title="Copy conversation transcript"
            aria-label="Copy conversation transcript"
          >
            <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <rect x="7" y="7" width="9.5" height="9.5" rx="2" />
              <path d="M13 7V5a1.5 1.5 0 0 0-1.5-1.5h-6A1.5 1.5 0 0 0 4 5v6A1.5 1.5 0 0 0 5.5 12.5H7" />
            </svg>
          </button>
        {/if}

        {#if onClose}
          <button
            type="button"
            class="topbar-icon-btn"
            onclick={onClose}
            aria-label="Close"
            title="Close"
          >
            <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M5 5l10 10M15 5 5 15" />
            </svg>
          </button>
        {/if}

        {@render headerRight?.()}
      </div>
    </header>

    {#if error}
      <div class="error-banner" role="alert">
        <span>{error}</span>
        <button type="button" class="error-dismiss" onclick={() => (error = null)} aria-label="Dismiss error">
          ×
        </button>
      </div>
    {/if}

    {#if messages.length === 0}
      <div class="empty-stage">
        <div class="empty-hero">
          <h1 class="welcome-wordmark">
            {#if effectiveTorLocked}
              Private Tor Session
            {:else if localOnly}
              Local-Only Session
            {:else}
              LUCID
            {/if}
          </h1>
          <p class="welcome-sub">
            {#if effectiveTorLocked}
              Routed over Tor · chat history stays in memory
            {:else if localOnly}
              Inference pinned strictly to this device
            {:else if activeShardBanner}
              {activeShardBanner}
            {:else if selectedSupportsVision}
              Private multimodal intelligence · drop or paste an image anytime
            {:else}
              Private intelligence across your trusted devices
            {/if}
          </p>

          <div class="centered-composer">
            {@render composerCard()}
          </div>

          {#if selectedModel || !effectiveTorLocked}
            <div class="starter-pills" aria-label="Quick starters">
              {#if !effectiveTorLocked}
                <button type="button" class="starter-pill" disabled={busy} onclick={() => {
                  lumenOpen = true; draft = "/image "; void refreshLumen(); requestAnimationFrame(() => textareaEl?.focus());
                }}>/image</button>
              {/if}
              {#if selectedModel}
              <button
                type="button"
                class="starter-pill"
                disabled={!networkReadiness.ready || busy}
                onclick={() => {
                  draft = "/chart ";
                  requestAnimationFrame(() => textareaEl?.focus());
                }}
              >
                /chart
              </button>
              <button
                type="button"
                class="starter-pill"
                disabled={!networkReadiness.ready || busy}
                onclick={() => {
                  draft = "/diagram ";
                  requestAnimationFrame(() => textareaEl?.focus());
                }}
              >
                /diagram
              </button>
              <button
                type="button"
                class="starter-pill"
                disabled={!networkReadiness.ready || busy}
                onclick={() => {
                  draft = "/research ";
                  requestAnimationFrame(() => textareaEl?.focus());
                }}
              >
                /research
              </button>
              <button
                type="button"
                class="starter-pill"
                disabled={!networkReadiness.ready || busy}
                onclick={() => {
                  draft = "/concise ";
                  requestAnimationFrame(() => textareaEl?.focus());
                }}
              >
                /concise
              </button>
              {#if selectedSupportsVision}
                <button
                  type="button"
                  class="starter-pill vision"
                  disabled={!networkReadiness.ready || busy}
                  onclick={() => imageInputEl?.click()}
                >
                  Analyze image
                </button>
              {/if}
              {/if}
            </div>
          {/if}
        </div>
      </div>
    {:else}
      <div class="messages" bind:this={messageList} onscroll={trackScroll}>
        <div class="messages-inner">
          {#each messages as message, msgIdx (msgIdx)}
            {#if message.kind === "compaction"}
              <div class="compaction-divider">
                <button
                  type="button"
                  class="compaction-toggle"
                  aria-expanded={openSummaryIndex === msgIdx}
                  onclick={() => (openSummaryIndex = openSummaryIndex === msgIdx ? null : msgIdx)}
                  title="Show the summary the model now sees in place of the turns above"
                >
                  <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <path d="M2.5 2.5 6.5 6.5M6.5 3v3.5H3M13.5 13.5l-4-4M9.5 13V9.5H13" />
                  </svg>
                  <span>Compacted earlier turns</span>
                  <svg class="compaction-chevron" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <path d="m6 4 4 4-4 4" />
                  </svg>
                </button>
              </div>
              {#if openSummaryIndex === msgIdx}
                <div class="compaction-summary">
                  <p class="compaction-summary-label">
                    The model sees this summary instead of the turns above. They stay here for you.
                  </p>
                  <div class="compaction-summary-text">{message.content}</div>
                </div>
              {/if}
            {:else}
            <article class:user={message.role === "user"} class="message">
              {#if message.toolActivities && message.toolActivities.length > 0}
                {@const rollup = summarizeToolRollup(message.toolActivities)}
                <details class="tool-rollup">
                  <summary class="tool-rollup-summary">
                    <span
                      class="tool-dot"
                      class:ok={rollup.state === "done"}
                      class:err={rollup.state === "error"}
                      class:run={rollup.state === "running"}
                    ></span>
                    <span class="tool-rollup-label">{rollup.label}</span>
                    {#if rollup.detail}
                      <span class="tool-rollup-detail truncate">{rollup.detail}</span>
                    {/if}
                    <svg class="tool-rollup-chevron" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                      <path d="m6 4 4 4-4 4" />
                    </svg>
                  </summary>

                  <div class="tool-rollup-body">
                    {#each message.toolActivities as act, actIdx (`${act.id}:${actIdx}`)}
                      {@const argEntries = formatToolArguments(act.arguments)}
                      {@const rendered = renderStructuredOutput(act.output)}
                      {@const outputKey = `${msgIdx}:${act.id}:${actIdx}`}
                      <div class="tool-step">
                        <div class="tool-step-head">
                          <span
                            class="tool-dot"
                            class:ok={act.status === "done"}
                            class:err={act.status === "error" || act.status === "denied"}
                            class:run={act.status === "running"}
                          ></span>
                          <strong class="tool-step-name">{act.name}</strong>
                          <span class="tool-src">{act.source}</span>
                          <span class="tool-status">{act.status}</span>
                        </div>

                        {#if argEntries.length > 0}
                          <div class="tool-kv-grid">
                            {#each argEntries as entry, entryIdx (`${entryIdx}:${entry.id}`)}
                              <div class="tool-kv-row">
                                <span class="tool-kv-key">{entry.key}</span>
                                <span class="tool-kv-val">{entry.value}</span>
                              </div>
                            {/each}
                          </div>
                        {/if}

                        {#if rendered}
                          <div class="tool-rendered-out">
                            {#if rendered.kind === "kv" && rendered.entries}
                              <div class="tool-kv-grid">
                                {#each rendered.entries as entry, entryIdx (`${entryIdx}:${entry.id}`)}
                                  <div class="tool-kv-row">
                                    <span class="tool-kv-key">{entry.key}</span>
                                    <span class="tool-kv-val">{entry.value}</span>
                                  </div>
                                {/each}
                              </div>
                            {:else if rendered.kind === "list" && rendered.items}
                              <div class="tool-item-cards">
                                {#each rendered.items as item, idx (idx)}
                                  <div class="tool-item-card">
                                    {#if item.title}
                                      <div class="tool-item-title">{item.title}</div>
                                    {/if}
                                    {#each item.fields as field, fieldIdx (`${fieldIdx}:${field.id}`)}
                                      <div class="tool-kv-row compact">
                                        <span class="tool-kv-key">{field.key}</span>
                                        <span class="tool-kv-val">{field.value}</span>
                                      </div>
                                    {/each}
                                  </div>
                                {/each}
                              </div>
                            {:else if rendered.text}
                              <div class="tool-text-out">
                                {expandedToolOutputs[outputKey] && rendered.fullText
                                  ? rendered.fullText
                                  : rendered.text}
                              </div>
                              {#if rendered.truncated}
                                <button
                                  type="button"
                                  class="tool-more-btn"
                                  onclick={() =>
                                    (expandedToolOutputs = {
                                      ...expandedToolOutputs,
                                      [outputKey]: !expandedToolOutputs[outputKey],
                                    })}
                                >
                                  {expandedToolOutputs[outputKey] ? "Show less" : "Show full output"}
                                </button>
                              {/if}
                            {/if}
                          </div>
                        {/if}
                      </div>
                    {/each}
                  </div>
                </details>
              {/if}

              {#if message.generatedImages?.length}
                {#each message.generatedImages as image (image.cid)}
                  <figure class="lumen-result">
                    <button type="button" class="message-image-btn" onclick={() => (lightboxImage = image.data_url)} title="View generated image">
                      <img src={image.data_url} alt="LUMEN generated artwork" />
                    </button>
                    <figcaption>Verified · {image.route === "distributed" ? "Trusted Circle" : "Local"} · {image.model} · {image.width} × {image.height} · {(image.duration_ms / 1000).toFixed(1)}s · seed {image.seed}
                      {#if image.block_counts?.length}<span>{image.block_counts.join(" + ")} blocks (local + helpers)</span>{/if}
                      <button type="button" class="msg-action-btn" onclick={async () => {
                        try { await lumenApi.exportPng(image); } catch (e) { error = String(e); }
                      }}>Save PNG</button>
                      {#if lumenStatus.models.some((model) => model.profile === "flux3-klein")}
                        <button type="button" class="msg-action-btn" disabled={busy || effectiveTorLocked} onclick={() => {
                          lumenOpen = true;
                          if (!lumenCanEdit) lumenModel = lumenStatus.models.find((model) => model.profile === "flux3-klein")!.alias;
                          lumenReference = image.data_url;
                          lumenSize = `${image.width}x${image.height}`;
                          lumenSeed = "";
                          draft = "/image ";
                          requestAnimationFrame(() => textareaEl?.focus());
                        }}>Edit with FLUX.3</button>
                      {/if}
                      {#if image.prompt}
                        <button type="button" class="msg-action-btn" disabled={busy || effectiveTorLocked} onclick={() => {
                          lumenOpen = true;
                          lumenModel = image.model;
                          lumenSize = `${image.width}x${image.height}`;
                          lumenSeed = "";
                          lumenReference = null;
                          draft = "/image " + image.prompt;
                          requestAnimationFrame(() => textareaEl?.focus());
                        }}>Try again</button>
                      {/if}
                    </figcaption>
                  </figure>
                {/each}
              {/if}
              {#if message.capabilityArtifacts?.length}
                {#each message.capabilityArtifacts as item (item.ref)}
                  <CapabilityArtifactCard
                    artifact={item.artifact}
                    artifactRef={item.ref}
                    {onCopy}
                    onSave={saveCapabilityArtifact}
                    onExpandImage={(url) => (lightboxImage = url)}
                  />
                {/each}
              {/if}
              {#if message.images && message.images.length > 0}
                <div class="message-images" aria-label="Attached images">
                  {#each message.images as imgSrc, idx (idx)}
                    <button
                      type="button"
                      class="message-image-btn"
                      onclick={() => (lightboxImage = imgSrc)}
                      title="View full image"
                    >
                      <img src={imgSrc} alt={`Attached image ${idx + 1}`} />
                    </button>
                  {/each}
                </div>
              {/if}
              {#if message.files && message.files.length > 0}
                <div class="message-files" aria-label="Attached files">
                  {#each message.files as file, idx (idx)}
                    <span
                      class="file-chip"
                      class:unavailable={!file.base64}
                      title={`${fileSummary(file)} · ${file.ref}${file.base64 ? "" : " · no longer available to tools (chat reopened or compacted)"}`}
                    >
                      {@render fileIcon(file.mime)}
                      <span class="file-chip-name truncate">{file.name}</span>
                      <span class="file-chip-ref">{file.ref}</span>
                    </span>
                  {/each}
                </div>
              {/if}
              {#if message.mcpContext && message.mcpContext.length > 0}
                <div class="message-files" aria-label="Attached MCP resources and prompts">
                  {#each message.mcpContext as item, idx (idx)}
                    <span
                      class="file-chip"
                      class:unavailable={item.text === undefined}
                      title={`${item.kind === "prompt" ? "MCP prompt" : "MCP resource"} from ${item.serverName}${item.kind === "resource" ? ` · ${item.ref}` : ""}${item.text === undefined ? " · content not kept after the chat was closed" : ""}`}
                    >
                      {@render mcpIcon(item.kind)}
                      <span class="file-chip-name truncate">{item.label}</span>
                      <span class="file-chip-ref">{item.serverName}</span>
                    </span>
                  {/each}
                </div>
              {/if}

              {#if message.content}
                {#if message.role === "assistant"}
                  <RichMessage
                    content={message.content}
                    streaming={message.status === "streaming"}
                    {onCopy}
                  />
                {:else}
                  <div class="message-content">{message.content}</div>
                {/if}
              {/if}

              {#if message.status === "streaming" && !pendingMcp && (!message.content || message.statusMessage)}
                <div class="thinking-row" role="status">
                  <span class="thinking-dots" aria-hidden="true">
                    <span></span><span></span><span></span>
                  </span>
                  <span>{message.statusMessage || "Thinking…"}</span>
                </div>
              {:else if message.status === "stopped"}
                <div class="reply-status" role="status">Stopped</div>
              {:else if message.status === "interrupted"}
                <div class="reply-status">Interrupted</div>
              {/if}

              {#if canContinueReply(message) && message.status !== "streaming"}
                <div class="length-notice" role="status">
                  <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <circle cx="8" cy="8" r="6.25" />
                    <path d="M8 4.75v3.75M8 11.25h.01" />
                  </svg>
                  <span>This reply reached the reply length limit.</span>
                  {#if msgIdx === messages.length - 1}
                    <button
                      type="button"
                      class="length-continue-btn"
                      onclick={() => void continueReply()}
                      disabled={busy || mcpInProgress || mcpLoading !== null || !selectedModel || !networkReadiness.ready}
                    >
                      <span>Continue</span>
                      <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.7" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                        <path d="m6 4 4 4-4 4" />
                      </svg>
                    </button>
                  {/if}
                  {#if onOpenSettings}
                    <button type="button" class="inline-link-btn" onclick={onOpenSettings}>Change limit</button>
                  {/if}
                </div>
              {/if}

              {#if message.contextNote}
                <div class="context-note">
                  <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <circle cx="8" cy="8" r="6.25" />
                    <path d="M8 7.25v4M8 4.75h.01" />
                  </svg>
                  <span>{message.contextNote}</span>
                </div>
              {/if}

              {#if message.role === "assistant" && message.status !== "streaming" && (message.content || message.evidence)}
                <div class="message-footer">
                  <div class="message-actions">
                    {#if message.content}
                      <button
                        type="button"
                        class="msg-action-btn"
                        onclick={() => void copyReplyWithFeedback(message.content, msgIdx)}
                        aria-label="Copy assistant reply"
                        title="Copy reply"
                      >
                        {#if copiedMessageIndex === msgIdx}
                          <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                            <path d="M3.5 8.5 6.5 11.5 12.5 4.5" />
                          </svg>
                          <span>Copied</span>
                        {:else}
                          <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                            <rect x="5.5" y="5.5" width="8" height="8" rx="1.5" />
                            <path d="M10.5 5.5V4A1.5 1.5 0 0 0 9 2.5H4A1.5 1.5 0 0 0 2.5 4v5A1.5 1.5 0 0 0 4 10.5h1.5" />
                          </svg>
                        {/if}
                      </button>
                    {/if}

                    {#if msgIdx === messages.length - 1 && !busy}
                      <button
                        type="button"
                        class="msg-action-btn"
                        onclick={() => void regenerateLastReply()}
                        disabled={mcpInProgress || mcpLoading !== null}
                        aria-label="Regenerate reply"
                        title="Regenerate reply"
                      >
                        <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                          <path d="M13 8a5 5 0 1 1-1.35-3.42L13 6" />
                          <path d="M13 2.75V6H9.75" />
                        </svg>
                      </button>
                    {/if}
                  </div>

                  {#if message.evidence}
                    <button
                      type="button"
                      class="provenance-chip"
                      class:verified={isEvidenceVerified(message.evidence)}
                      class:unverified={message.evidence.receipt_verified === false}
                      class:public={message.evidence.route === "public-pool"}
                      onclick={() =>
                        (expandedEvidenceIndex = expandedEvidenceIndex === msgIdx ? null : msgIdx)}
                      aria-expanded={expandedEvidenceIndex === msgIdx}
                      title="Inspect response provenance"
                    >
                      <span class="prov-dot" aria-hidden="true"></span>
                      <span>{provenanceRouteLabel(message)}</span>
                      {#if message.evidence.route !== "local"}
                        <span class="prov-sep" aria-hidden="true">·</span>
                        <span>{evidenceVerificationLabel(message.evidence)}</span>
                      {/if}
                    </button>
                  {/if}
                </div>

                {#if expandedEvidenceIndex === msgIdx && message.evidence}
                  {@const toolsBadge = formatProvenanceToolsBadge(
                    message.toolActivities?.length ?? 0,
                    message.toolsOffered,
                  )}
                  <div class="evidence-details" aria-label="Response provenance">
                    <span class="badge" class:public={message.evidence.route === "public-pool"}>
                      Route: {routeLabel(message.evidence.route)}
                    </span>
                    <span class="badge" class:verified={isEvidenceVerified(message.evidence)}>
                      Verification: {evidenceVerificationLabel(message.evidence)}
                    </span>
                    {#if message.shardSummary}
                      <span class="badge sharded">{message.shardSummary}</span>
                    {/if}
                    {#if toolsBadge}
                      <span class="badge">{toolsBadge}</span>
                    {/if}
                    {#if message.evidence.receipt_verified !== null}
                      <span
                        class="badge"
                        class:verified={message.evidence.receipt_verified}
                        class:unverified={!message.evidence.receipt_verified}
                      >
                        Receipt: {message.evidence.receipt_verified ? "verified" : "unverified"}
                      </span>
                    {/if}
                    <p class="evidence-note">{provenanceScopeNote(message)}</p>
                    <button
                      type="button"
                      class="evidence-copy-btn"
                      onclick={() => void copyProvenanceWithFeedback(message, msgIdx)}
                    >
                      {copiedProvenanceIndex === msgIdx ? "Copied" : "Copy provenance JSON"}
                    </button>
                  </div>
                {/if}
              {/if}
            </article>
            {/if}
          {/each}

          {#if pendingApproval}
            {@const hiddenChars = pendingApproval.preview.hiddenChars}
            <div class="approval-card" role="alertdialog" aria-label="Approve tool execution">
              <div class="approval-head">
                <div>
                  <strong>Allow tool: {pendingApproval.displayName}?</strong>
                  <span class="tool-src">{pendingApproval.source} · {approvalScopeNote(pendingApproval)}</span>
                </div>
              </div>
              <div class="approval-args">
                <div class="approval-args-head">
                  <span>Arguments</span>
                  {#if hiddenChars > 0}
                    <span
                      class="approval-hidden-badge"
                      title="Invisible, control and text-direction characters can make text read differently from what runs. Each one is shown as a \uXXXX code."
                    >
                      {hiddenChars === 1 ? "1 hidden character" : `${hiddenChars} hidden characters`} · shown as \uXXXX
                    </span>
                  {/if}
                </div>
                <div
                  class="approval-json mono"
                  role="textbox"
                  aria-readonly="true"
                  aria-multiline="true"
                  aria-label="Exact tool arguments"
                  tabindex="0">{pendingApproval.preview.json}</div>
              </div>
              {#if confirmingAlways}
                <div class="approval-warning-box" role="alert">
                  <p class="approval-warning-text">
                    <strong>Always allow {pendingApproval.displayName}?</strong>
                    Future local and Trusted Circle chats will run <strong>{pendingApproval.displayName}</strong> automatically
                    without asking. Public Pool chats never run tools. You can revoke this anytime
                    in Tools &amp; Skills.
                  </p>
                  <div class="approval-actions">
                    <button
                      type="button"
                      class="confirm-always-btn small"
                      onclick={() => pendingApproval?.resolve("always")}
                    >
                      Always Allow {pendingApproval.displayName}
                    </button>
                    <button
                      type="button"
                      class="ghost small"
                      onclick={() => (confirmingAlways = false)}
                    >
                      Cancel
                    </button>
                  </div>
                </div>
              {:else}
                <div class="approval-actions">
                  <button
                    type="button"
                    class="primary small"
                    onclick={() => pendingApproval?.resolve("once")}
                    title="Allow this single tool call"
                  >
                    Allow
                  </button>
                  {#if capabilityIdForTool(pendingApproval.call.function.name) === null}
                  <button
                    type="button"
                    class="ghost small"
                    onclick={() => pendingApproval?.resolve("session")}
                    title={`Allow ${pendingApproval.displayName} for the rest of this chat`}
                  >
                    Allow Chat
                  </button>
                  {#if !pendingApproval.neverAlways}
                  <button
                    type="button"
                    class="ghost small warning-text"
                    onclick={() => (confirmingAlways = true)}
                    title={`Always allow ${pendingApproval.displayName} across local and Trusted Circle chats`}
                  >
                    Always
                  </button>
                  {/if}
                  {/if}
                  <button
                    type="button"
                    class="ghost small danger-text"
                    onclick={() => pendingApproval?.resolve("deny")}
                  >
                    Deny
                  </button>
                </div>
              {/if}
            </div>
          {/if}

          {#if pendingMcp}
            <form
              class="approval-card mcp-input-card"
              aria-labelledby="mcp-input-title"
              autocomplete="off"
              onsubmit={(event) => {
                event.preventDefault();
                answerMcpInput("accept");
              }}
            >
              <div class="approval-head" role="status">
                <div>
                  <strong id="mcp-input-title">MCP input requested</strong>
                  <span class="tool-src"><bdi>{pendingMcp.source}</bdi> · Round {pendingMcp.round} of 3 · 5-minute limit</span>
                </div>
              </div>
              {#if pendingMcp.forms.length}
                <span class="tool-src">Your answers go to this server. Never enter passwords or API keys.</span>
                <div class="mcp-fields">
                  {#each pendingMcp.forms as form (form.id)}
                    <fieldset>
                      <legend><bdi>{form.message}</bdi></legend>
                      {#if form.title}<strong><bdi>{form.title}</bdi></strong>{/if}
                      {#if form.description}<div class="tool-src"><bdi>{form.description}</bdi></div>{/if}
                      {#each form.fields as field (field.key)}
                        <label>
                          <span class="mcp-label">
                            <bdi>{field.label}</bdi>
                            {#if field.label.toLowerCase() !== field.key.toLowerCase()}<code>(<bdi>{field.key}</bdi>)</code>{/if}
                            {#if field.required}<span class="tool-src">Required</span>{/if}
                          </span>
                          {#if field.description}<span class="tool-src"><bdi>{field.description}</bdi></span>{/if}
                          {#if field.enum}
                            <select bind:value={field.value} required={field.required}>
                              <option value={undefined}>Choose an option…</option>
                              {#each field.enum as option, index}
                                <option value={option}>{field.enumNames?.[index] ? `${field.enumNames[index]} (${option})` : option}</option>
                              {/each}
                            </select>
                          {:else if field.type === "boolean"}
                            <input
                              type="checkbox"
                              checked={field.value === true}
                              onchange={(event) => (field.value = event.currentTarget.checked)}
                            />
                          {:else if field.type === "string"}
                            <input type="text" maxlength={MCP_TEXT_LIMIT} bind:value={field.value} required={field.required} />
                          {:else}
                            <input
                              type="number"
                              step={field.type === "integer" ? 1 : "any"}
                              bind:value={field.value}
                              required={field.required}
                            />
                          {/if}
                        </label>
                      {/each}
                    </fieldset>
                  {/each}
                </div>
              {/if}
              {#if pendingMcp.requestsRoots}
                <div class="approval-warning-box">
                  <p class="approval-warning-text">
                    Submit shares the paths of your approved folders with this server.
                    Decline or Cancel shares no paths.
                  </p>
                </div>
              {/if}
              {#if pendingMcp.error}
                <span class="danger-text" role="alert">{pendingMcp.error}</span>
              {/if}
              <div class="approval-actions">
                <button type="submit" class="primary small">Submit</button>
                <button type="button" class="ghost small" onclick={() => answerMcpInput("decline")}>Decline</button>
                <button type="button" class="ghost small" onclick={() => answerMcpInput("cancel")}>Cancel</button>
              </div>
            </form>
          {/if}

          {#if pendingSpillover}
            <div
              class="approval-card spillover-card"
              role="alertdialog"
              aria-labelledby="spillover-title"
              aria-describedby="spillover-detail"
            >
              <div class="approval-head">
                <div>
                  <strong id="spillover-title" class="spillover-title">
                    <svg viewBox="0 0 20 20" aria-hidden="true"><circle cx="10" cy="10" r="7.5" /><path d="M2.5 10h15M10 2.5c2.2 2.1 3.2 4.6 3.2 7.5s-1 5.4-3.2 7.5c-2.2-2.1-3.2-4.6-3.2-7.5s1-5.4 3.2-7.5z" /></svg>
                    {publicSpilloverPrompt(pendingSpillover.capabilityId)}
                  </strong>
                  <span class="tool-src" id="spillover-detail">
                    No device on this computer or in your Trusted Circle offers <code>{pendingSpillover.capabilityId}</code>.
                    {pendingSpillover.providerCount > 0
                      ? `${pendingSpillover.providerCount} Public Pool ${pendingSpillover.providerCount === 1 ? "provider" : "providers"} can.`
                      : "The Public Pool can."}
                    A pseudonymous volunteer receives only this request, not your conversation.
                  </span>
                </div>
              </div>
              {#if pendingSpillover.args.length > 0}
                <div class="tool-kv-grid approval-kv">
                  {#each pendingSpillover.args as entry, entryIdx (`${entryIdx}:${entry.id}`)}
                    <div class="tool-kv-row">
                      <span class="tool-kv-key">{entry.key}</span>
                      <span class="tool-kv-val">{entry.value}</span>
                    </div>
                  {/each}
                </div>
              {/if}
              {#if pendingSpillover.inputLabel}
                <div class="spillover-input">Also sends {pendingSpillover.inputLabel}.</div>
              {/if}
              <div class="approval-actions">
                <button
                  type="button"
                  class="primary small"
                  onclick={() => pendingSpillover?.resolve(true)}
                  title="Run this one request on the Public Pool"
                >
                  Allow Once (Public Pool)
                </button>
                <button
                  type="button"
                  class="ghost small danger-text"
                  onclick={() => pendingSpillover?.resolve(false)}
                >
                  Deny
                </button>
              </div>
            </div>
          {/if}
        </div>
      </div>

      <div class="composer-dock">
        {#if showJumpToBottom}
          <button
            type="button"
            class="jump-bottom-btn"
            onclick={scrollToBottom}
            aria-label="Scroll to latest message"
            title="Scroll to latest message"
          >
            <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M10 4.5v11M5.5 11l4.5 4.5L14.5 11" />
            </svg>
          </button>
        {/if}
        {@render composerCard()}
      </div>
    {/if}
  </div>
</section>

{#if openThreadMenu}
  {@const menuThread = openThreadMenu.thread}
  <div
    bind:this={threadMenuEl}
    class="thread-popover"
    role="menu"
    aria-label={`Actions for ${menuThread.title}`}
    style={`top: ${openThreadMenu.top}px; left: ${openThreadMenu.left}px;`}
  >
    <button
      type="button"
      class="thread-pop-item"
      role="menuitem"
      onclick={() => {
        openThreadMenu = null;
        void togglePinThread(menuThread);
      }}
    >
      <svg class="pop-ico" viewBox="0 0 16 16" fill={menuThread.pinned ? "currentColor" : "none"} stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="M9.8 2.2 13.8 6.2 12 8l-1.3-.3-2.5 2.5.4 2.1-1.3 1.3-2.4-2.4-2.7 2.7M4.9 11.1 2.5 8.7l1.3-1.3 2.1.4 2.5-2.5L8 4l1.8-1.8Z" />
      </svg>
      <span>{menuThread.pinned ? "Unpin" : "Pin"}</span>
      <span class="pop-kbd">P</span>
    </button>

    <button
      type="button"
      class="thread-pop-item"
      role="menuitem"
      onclick={() => {
        openThreadMenu = null;
        renamingThreadId = menuThread.id;
        renameDraft = menuThread.title;
      }}
    >
      <svg class="pop-ico" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="M11.3 2.7a1.5 1.5 0 0 1 2.1 2.1L5.8 12.4 2.5 13.5l1.1-3.3 7.7-7.5Z" />
      </svg>
      <span>Rename</span>
      <span class="pop-kbd">R</span>
    </button>

    <button
      type="button"
      class="thread-pop-item"
      role="menuitem"
      onclick={() => void openThreadInfoModal(menuThread)}
    >
      <svg class="pop-ico" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <circle cx="8" cy="8" r="6" />
        <path d="M8 7.2v3.6" />
        <circle cx="8" cy="5.1" r="0.6" fill="currentColor" stroke="none" />
      </svg>
      <span>Info</span>
      <span class="pop-kbd">I</span>
    </button>

    {#if folders.length > 0}
      <button
        type="button"
        class="thread-pop-item"
        class:expanded={openThreadMenu.showFolders}
        role="menuitem"
        aria-expanded={openThreadMenu.showFolders}
        onclick={() => {
          if (openThreadMenu) {
            openThreadMenu = { ...openThreadMenu, showFolders: !openThreadMenu.showFolders };
          }
        }}
      >
        <svg class="pop-ico" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M2 4.5A1.5 1.5 0 0 1 3.5 3h2.6l1.4 1.5h5A1.5 1.5 0 0 1 14 6v5.5a1.5 1.5 0 0 1-1.5 1.5h-9A1.5 1.5 0 0 1 2 11.5v-7Z" />
        </svg>
        <span>Move to folder</span>
        <svg class="pop-chev" class:rotated={openThreadMenu.showFolders} viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M6.25 4.5 9.75 8l-3.5 3.5" />
        </svg>
      </button>

      {#if openThreadMenu.showFolders}
        <div class="thread-pop-sub">
          <button
            type="button"
            class="thread-pop-sub-item"
            class:selected={!menuThread.folder}
            onclick={() => void moveThreadToFolder(menuThread.id, null)}
          >
            <span class="truncate">Unfiled</span>
            {#if !menuThread.folder}
              <span class="pop-check">✓</span>
            {/if}
          </button>
          {#each folders as f (f)}
            <button
              type="button"
              class="thread-pop-sub-item"
              class:selected={menuThread.folder === f}
              onclick={() => void moveThreadToFolder(menuThread.id, f)}
            >
              <span class="truncate">{f}</span>
              {#if menuThread.folder === f}
                <span class="pop-check">✓</span>
              {/if}
            </button>
          {/each}
        </div>
      {/if}
    {/if}

    <div class="thread-pop-sep" role="separator"></div>

    <button
      type="button"
      class="thread-pop-item danger"
      role="menuitem"
      onclick={() => {
        openThreadMenu = null;
        void removeThread(menuThread.id);
      }}
    >
      <svg class="pop-ico" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.45" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="M3 4.5h10M6 4.5V3.2c0-.4.3-.7.7-.7h2.6c.4 0 .7.3.7.7v1.3M4.5 4.5l.6 8.1c0 .5.4.9 1 .9h3.8c.5 0 .9-.4 1-.9l.6-8.1M6.8 7v4M9.2 7v4" />
      </svg>
      <span>Delete</span>
    </button>
  </div>
{/if}

{#if chatInfoLoading || chatInfoError || chatInfoStats}
  <div
    class="chat-info-backdrop"
    tabindex="-1"
    onclick={(e) => {
      if (e.target === e.currentTarget) {
        chatInfoThread = null;
        chatInfoLoading = false;
        chatInfoError = null;
      }
    }}
    onkeydown={(e) => {
      if (e.key === "Escape") {
        chatInfoThread = null;
        chatInfoLoading = false;
        chatInfoError = null;
      }
    }}
    role="dialog"
    aria-modal="true"
    aria-labelledby="chat-info-title"
  >
    <div class="chat-info-modal">
      <div class="chat-info-head">
        <div class="chat-info-title-block">
          <h2 id="chat-info-title">{chatInfoStats?.thread.title || "Chat Info"}</h2>
          {#if chatInfoStats}
            <p class="chat-info-sub">
              Created {formatExactDateTime(chatInfoStats.thread.created_at_ms)}
              · Updated {formatExactDateTime(chatInfoStats.thread.updated_at_ms)}
              {#if chatInfoStats.thread.folder}
                · Folder: {chatInfoStats.thread.folder}
              {/if}
              {#if chatInfoStats.thread.pinned}
                · Pinned
              {/if}
            </p>
          {/if}
        </div>
        <button
          type="button"
          class="ghost chat-info-close-btn"
          onclick={() => {
            chatInfoThread = null;
            chatInfoLoading = false;
            chatInfoError = null;
          }}
          aria-label="Close"
          title="Close (Esc)"
        >
          <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <path d="M5 5l10 10M15 5 5 15" />
          </svg>
        </button>
      </div>

      <div class="chat-info-body">
        {#if chatInfoLoading}
          <p class="chat-info-empty">Loading chat details…</p>
        {:else if chatInfoError}
          <p class="chat-info-error" role="alert">{chatInfoError}</p>
        {:else if chatInfoStats}
          <div class="chat-info-kpis">
            <div class="chat-info-kpi">
              <span class="kpi-label">Turns</span>
              <strong class="kpi-val">{chatInfoStats.assistantMessages}</strong>
              <span class="kpi-sub">
                {chatInfoStats.totalMessages} msgs ({chatInfoStats.userMessages} user · {chatInfoStats.assistantMessages} reply)
              </span>
            </div>

            <div class="chat-info-kpi">
              <span class="kpi-label">Tokens</span>
              {#if chatInfoStats.hasExactTokens}
                <strong class="kpi-val">{chatInfoStats.exactTotalTokens.toLocaleString()}</strong>
                <span class="kpi-sub">
                  {chatInfoStats.exactPromptTokens.toLocaleString()} in · {chatInfoStats.exactCompletionTokens.toLocaleString()} out
                </span>
              {:else}
                <strong class="kpi-val">~{chatInfoStats.estimatedTotalTokens.toLocaleString()}</strong>
                <span class="kpi-sub">Estimated ({chatInfoStats.totalChars.toLocaleString()} chars)</span>
              {/if}
            </div>

            <div class="chat-info-kpi">
              <span class="kpi-label">Generation</span>
              <strong class="kpi-val">
                {chatInfoStats.avgTokPerSec ? `${chatInfoStats.avgTokPerSec.toFixed(1)} tok/s` : "—"}
              </strong>
              <span class="kpi-sub">
                {chatInfoStats.totalDurationMs > 0
                  ? `${formatDurationMs(chatInfoStats.totalDurationMs)} total`
                  : "No timing recorded"}
              </span>
            </div>

            <div class="chat-info-kpi">
              <span class="kpi-label">Payload &amp; Tools</span>
              <strong class="kpi-val">
                {chatInfoStats.approxPayloadBytes >= 1024
                  ? `${(chatInfoStats.approxPayloadBytes / 1024).toFixed(1)} KB`
                  : `${chatInfoStats.approxPayloadBytes} B`}
              </strong>
              <span class="kpi-sub">
                {chatInfoStats.totalImages} img · {chatInfoStats.totalToolCalls} tool calls
              </span>
            </div>
          </div>

          {#if chatInfoThread?.id === currentThreadId}
            <section class="chat-info-section" aria-labelledby="chat-info-context-heading">
              <h3 id="chat-info-context-heading">Context Window</h3>
              <div
                class="context-meter"
                class:elevated={contextUsage.level === "elevated"}
                class:critical={contextUsage.level === "critical"}
              >
                <div class="context-meter-head">
                  <strong>
                    {formatTokenCount(contextUsage.used)} of {formatTokenCount(contextUsage.max)} tokens
                  </strong>
                  <span>{contextUsage.percent}%</span>
                </div>
                <div
                  class="context-meter-track"
                  role="meter"
                  aria-label="Context window used by the next request"
                  aria-valuemin={0}
                  aria-valuemax={contextUsage.max}
                  aria-valuenow={Math.min(contextUsage.used, contextUsage.max)}
                  aria-valuetext={contextGaugeLabel}
                >
                  <span class="context-meter-fill" style:width={`${Math.min(100, contextUsage.percent)}%`}></span>
                  <span class="context-meter-mark" style:left={`${autoCompactPercent}%`}></span>
                </div>
                <p class="context-meter-note">
                  {contextUsage.calibrated
                    ? "The next request, calibrated to the prompt size this model measured."
                    : "The next request, estimated at about 4 characters per token until a reply measures it."}
                </p>
              </div>
              <dl class="chat-info-kv">
                {#if lastMeasuredPrompt && lastMeasuredPrompt.threadId === currentThreadId}
                  <div>
                    <dt>Last request (measured)</dt>
                    <dd>{lastMeasuredPrompt.tokens.toLocaleString()} prompt tokens</dd>
                  </div>
                {/if}
                {#if contextHistory.imagesSent + contextHistory.imagesOmitted > 0}
                  <div>
                    <dt>Images in the next request</dt>
                    <dd>
                      {contextHistory.imagesSent} sent{contextHistory.imagesOmitted > 0
                        ? ` · ${contextHistory.imagesOmitted} earlier omitted`
                        : ""}
                    </dd>
                  </div>
                {/if}
                <div>
                  <dt>Compacted</dt>
                  <dd>{compactionCount === 0 ? "Not yet" : `${compactionCount} time${compactionCount === 1 ? "" : "s"}`}</dd>
                </div>
                <div>
                  <dt>Auto-compact</dt>
                  <dd>
                    {autoCompact
                      ? `On, at ${autoCompactPercent}%`
                      : "Off, the oldest turns are left out instead"}
                  </dd>
                </div>
                <div>
                  <dt>Reply length limit</dt>
                  <dd>
                    {formatTokenCount(outputTokenLimit ?? DEFAULT_OUTPUT_TOKENS)} tokens · {formatTokenCount(contextReplyReserve)} kept free
                  </dd>
                </div>
              </dl>
              {#if canCompact || compacting}
                <div class="context-compact-row">
                  <button
                    type="button"
                    class="context-compact-btn"
                    onclick={() => void compactConversation()}
                    disabled={busy}
                  >
                    <svg viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                      <path d="M2.5 2.5 6.5 6.5M6.5 3v3.5H3M13.5 13.5l-4-4M9.5 13V9.5H13" />
                    </svg>
                    <span>{compacting ? "Compacting…" : "Compact earlier turns"}</span>
                  </button>
                  <span class="context-meter-note">
                    Keeps the last {KEEP_RECENT_TURNS} turns verbatim. Your scrollback stays visible.
                  </span>
                </div>
              {/if}
            </section>
          {/if}

          <section class="chat-info-section">
            <h3>Models &amp; Routing</h3>
            {#if chatInfoStats.models.length > 0}
              <div class="chat-info-model-list">
                {#each chatInfoStats.models as m (m.model)}
                  {@const mSpeed =
                    m.completionTokens > 0 && m.evalDurationMs > 0
                      ? m.completionTokens / (m.evalDurationMs / 1000)
                      : null}
                  <div class="chat-info-model-row">
                    <div class="model-row-main">
                      <span class="mono model-row-name">{m.model}</span>
                      <span class="model-row-meta">
                        {m.turns} {m.turns === 1 ? "turn" : "turns"}
                        · {m.routeLabel}
                        {#if m.shardSummary}
                          · {m.shardSummary}
                        {/if}
                      </span>
                    </div>
                    <div class="model-row-metrics">
                      {#if m.promptTokens > 0 || m.completionTokens > 0}
                        <span>{(m.promptTokens + m.completionTokens).toLocaleString()} tok</span>
                      {/if}
                      {#if mSpeed}
                        <span>{mSpeed.toFixed(1)} tok/s</span>
                      {/if}
                      {#if m.totalDurationMs > 0}
                        <span>{formatDurationMs(m.totalDurationMs)}</span>
                      {/if}
                    </div>
                  </div>
                {/each}
              </div>
            {:else}
              <div class="chat-info-model-row">
                <span class="mono">{chatInfoStats.thread.model}</span>
                <span class="model-row-meta">No completed turns yet</span>
              </div>
            {/if}
          </section>

          <section class="chat-info-section">
            <h3>Receipts &amp; Storage</h3>
            <dl class="chat-info-kv">
              <div>
                <dt>Storage</dt>
                <dd>
                  {chatInfoStats.persisted
                    ? "Local disk only (0600, never synced)"
                    : "In-memory only (not saved to disk)"}
                </dd>
              </div>
              <div>
                <dt>Verified Receipts</dt>
                <dd>
                  {chatInfoStats.verifiedReceipts > 0
                    ? `${chatInfoStats.verifiedReceipts} Ed25519 verified`
                    : "Local / Trusted Circle execution"}
                </dd>
              </div>
              <div>
                <dt>Thread ID</dt>
                <dd>
                  <button
                    type="button"
                    class="inline-copy-link mono"
                    onclick={() => void onCopy(chatInfoStats.thread.id, "Thread ID")}
                    title="Copy thread UUID"
                  >
                    {chatInfoStats.thread.id}
                  </button>
                </dd>
              </div>
              {#if chatInfoStats.latestCommitment}
                <div>
                  <dt>Latest Commitment</dt>
                  <dd>
                    <button
                      type="button"
                      class="inline-copy-link mono"
                      onclick={() =>
                        void onCopy(chatInfoStats.latestCommitment ?? "", "Receipt commitment")}
                      title="Copy SHA-256 commitment"
                    >
                      {chatInfoStats.latestCommitment.slice(0, 20)}…{chatInfoStats.latestCommitment.slice(-12)}
                    </button>
                  </dd>
                </div>
              {/if}
            </dl>
          </section>

          {#if chatInfoStats.turns.length > 0}
            <section class="chat-info-section">
              <h3>Turn Ledger</h3>
              <div class="turn-ledger-wrap">
                <table class="turn-ledger">
                  <thead>
                    <tr>
                      <th>#</th>
                      <th>Model</th>
                      <th>Tokens</th>
                      <th>Speed</th>
                      <th>Time</th>
                      <th>Extra</th>
                      <th>Route</th>
                    </tr>
                  </thead>
                  <tbody>
                    {#each chatInfoStats.turns as row (row.index)}
                      <tr>
                        <td class="mono">{row.index}</td>
                        <td class="mono turn-model-cell" title={row.model}>
                          {formatShortModelName(row.model)}
                        </td>
                        <td class="mono">
                          {#if row.promptTokens != null || row.completionTokens != null}
                            {(row.promptTokens ?? 0).toLocaleString()} → {(row.completionTokens ?? 0).toLocaleString()}
                          {:else}
                            ~{row.estimatedTokens.toLocaleString()}
                          {/if}
                        </td>
                        <td class="mono">
                          {row.tokPerSec ? `${row.tokPerSec.toFixed(1)}/s` : "—"}
                        </td>
                        <td class="mono">
                          {row.totalDurationMs ? formatDurationMs(row.totalDurationMs) : "—"}
                        </td>
                        <td>
                          {#if row.images > 0 || row.toolCalls > 0}
                            {[
                              row.images > 0 ? `${row.images} img` : "",
                              row.toolCalls > 0 ? `${row.toolCalls} tool` : "",
                            ]
                              .filter(Boolean)
                              .join(" · ")}
                          {:else}
                            —
                          {/if}
                        </td>
                        <td>{row.routeLabel}</td>
                      </tr>
                    {/each}
                  </tbody>
                </table>
              </div>
            </section>
          {/if}
        {/if}
      </div>

      <div class="chat-info-footer">
        {#if chatInfoStats}
          <button
            type="button"
            class="ghost small"
            onclick={() => {
              const summary = {
                id: chatInfoStats.thread.id,
                title: chatInfoStats.thread.title,
                folder: chatInfoStats.thread.folder ?? null,
                pinned: Boolean(chatInfoStats.thread.pinned),
                created_at: new Date(chatInfoStats.thread.created_at_ms).toISOString(),
                updated_at: new Date(chatInfoStats.thread.updated_at_ms).toISOString(),
                turns: chatInfoStats.assistantMessages,
                messages: chatInfoStats.totalMessages,
                tokens: chatInfoStats.hasExactTokens
                  ? {
                      prompt: chatInfoStats.exactPromptTokens,
                      completion: chatInfoStats.exactCompletionTokens,
                      total: chatInfoStats.exactTotalTokens,
                    }
                  : { estimated_total: chatInfoStats.estimatedTotalTokens },
                avg_tok_per_sec: chatInfoStats.avgTokPerSec
                  ? Number(chatInfoStats.avgTokPerSec.toFixed(2))
                  : null,
                total_duration_ms: chatInfoStats.totalDurationMs,
                images: chatInfoStats.totalImages,
                tool_calls: chatInfoStats.totalToolCalls,
                models: chatInfoStats.models,
                latest_commitment: chatInfoStats.latestCommitment,
              };
              void onCopy(JSON.stringify(summary, null, 2), "Chat Info JSON");
            }}
          >
            Copy JSON
          </button>
        {/if}
        <button
          type="button"
          class="primary small"
          onclick={() => {
            chatInfoThread = null;
            chatInfoLoading = false;
            chatInfoError = null;
          }}
        >
          Close
        </button>
      </div>
    </div>
  </div>
{/if}

{#if lightboxImage}
  <div
    class="lightbox-backdrop"
    tabindex="-1"
    onclick={(e) => {
      if (e.target === e.currentTarget) lightboxImage = null;
    }}
    onkeydown={(e) => {
      if (e.key === "Escape") lightboxImage = null;
    }}
    role="dialog"
    aria-modal="true"
    aria-label="Image preview"
  >
    <div class="lightbox-frame">
      <img src={lightboxImage} alt="Attached preview" />
      <button class="ghost small lightbox-close" onclick={() => (lightboxImage = null)}>
        Close
      </button>
    </div>
  </div>
{/if}

{#if showToolsModal && toolsHub}
  <ToolsHubModal
    snapshot={toolsHub}
    initialTab={toolsModalTab}
    onUpdate={applyToolsHub}
    onClose={() => (showToolsModal = false)}
  />
{/if}

<style>
  .lumen-strip {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 8px 12px;
    border-bottom: 1px solid var(--border);
    background: var(--bg-subtle);
  }

  .lumen-setup-row,
  .lumen-controls-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
  }

  .lumen-setup-copy {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    font-size: 12.5px;
    color: var(--text-secondary);
    min-width: 0;
  }

  .lumen-status-dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    flex-shrink: 0;
    background: var(--text-secondary);
  }

  .lumen-status-dot.warn {
    background: var(--amber);
  }

  .lumen-controls-fields {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 6px;
    min-width: 0;
    flex: 1;
  }

  .lumen-mode-pill {
    font-size: 11px;
    font-weight: 600;
    padding: 3px 8px;
    border-radius: 999px;
    background: rgba(0, 113, 227, 0.14);
    color: var(--accent);
    letter-spacing: 0.01em;
    flex-shrink: 0;
  }

  .lumen-pill-select,
  input.lumen-seed-input,
  .lumen-pill-btn {
    height: 28px;
    border: 1px solid var(--border);
    border-radius: 8px;
    background: var(--bg-elevated);
    color: var(--text);
    font: inherit;
    font-size: 12px;
    padding: 0 8px;
    outline: none;
  }

  .lumen-pill-select:focus,
  input.lumen-seed-input:focus {
    border-color: var(--accent);
    box-shadow: 0 0 0 3px rgba(0, 113, 227, 0.16);
  }

  input.lumen-seed-input {
    width: 96px;
  }

  .lumen-pill-btn {
    display: inline-flex;
    align-items: center;
    padding: 0 10px;
    font-weight: 500;
  }

  .lumen-strip-actions {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    flex-shrink: 0;
  }

  .lumen-icon-btn {
    width: 26px;
    height: 26px;
    padding: 0;
    border: 1px solid transparent;
    border-radius: 7px;
    background: transparent;
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    justify-content: center;
  }

  .lumen-icon-btn svg {
    width: 14px;
    height: 14px;
    display: block;
  }

  .lumen-icon-btn:hover:not(:disabled) {
    background: var(--bg-hover);
    color: var(--text);
  }

  .lumen-strip-hint {
    font-size: 11.5px;
    line-height: 1.38;
    color: var(--amber);
  }

  .lumen-ref-strip {
    display: flex;
    align-items: center;
    gap: 9px;
    padding-top: 6px;
    border-top: 1px solid var(--border);
  }

  .lumen-reference {
    width: 34px;
    height: 34px;
    object-fit: cover;
    border-radius: 6px;
    border: 1px solid var(--border);
    flex-shrink: 0;
  }

  .lumen-ref-copy {
    font-size: 12px;
    color: var(--text-secondary);
    flex: 1;
    min-width: 0;
  }

  .lumen-result {
    margin: 8px 0;
    max-width: 540px;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .lumen-result img {
    width: 100%;
    max-height: 540px;
    object-fit: contain;
    border-radius: 12px;
    border: 1px solid var(--border);
    display: block;
  }

  .lumen-result figcaption {
    font-size: 12px;
    color: var(--text-secondary);
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 6px;
  }

  .chat-shell {
    display: flex;
    flex: 1;
    min-width: 0;
    min-height: 0;
    background: var(--bg);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    box-shadow: var(--shadow);
  }

  .chat-shell.bare {
    border: none;
    border-radius: 0;
    box-shadow: none;
    background: transparent;
  }

  /* Sidebar */
  .history-sidebar {
    width: 262px;
    flex-shrink: 0;
    display: flex;
    flex-direction: column;
    border-right: 1px solid var(--border);
    background: var(--bg-sidebar);
    min-height: 0;
  }

  .history-top {
    padding: 12px 12px 10px;
    display: flex;
    flex-direction: column;
    gap: 9px;
    border-bottom: 1px solid var(--border);
  }

  .history-title-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }

  .sidebar-heading {
    font-size: 13px;
    font-weight: 650;
    letter-spacing: -0.01em;
    color: var(--text);
  }

  .sidebar-menu-wrap {
    position: relative;
  }

  .sidebar-menu-btn {
    width: 26px;
    height: 26px;
    padding: 0;
    border-radius: 7px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    transition: background 0.12s ease, color 0.12s ease, border-color 0.12s ease;
  }

  .sidebar-menu-btn:hover,
  .sidebar-menu-btn.open {
    background: var(--bg-hover);
    color: var(--text);
  }

  .sidebar-menu-btn svg {
    width: 14px;
    height: 14px;
  }

  .sidebar-menu-popover {
    position: absolute;
    top: calc(100% + 4px);
    right: 0;
    min-width: 170px;
    padding: 4px;
    border-radius: 10px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    box-shadow: 0 10px 28px rgba(0, 0, 0, 0.16), 0 2px 6px rgba(0, 0, 0, 0.08);
    z-index: 60;
    display: flex;
    flex-direction: column;
    gap: 1px;
  }

  .sidebar-menu-item {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    width: 100%;
    padding: 6px 9px;
    border: 0;
    border-radius: 7px;
    background: transparent;
    color: var(--text);
    font-size: 12.5px;
    font-weight: 500;
    text-align: left;
  }

  .sidebar-menu-item:hover:not(:disabled) {
    background: var(--bg-subtle);
  }

  .sidebar-menu-kbd {
    font-size: 11px;
    color: var(--text-secondary);
    font-weight: 500;
  }

  .sidebar-menu-sep {
    height: 1px;
    margin: 3px 5px;
    background: var(--border);
  }

  .search-wrap {
    position: relative;
    display: flex;
    align-items: center;
  }

  .search-ico {
    position: absolute;
    left: 9px;
    width: 13px;
    height: 13px;
    color: var(--text-secondary);
    pointer-events: none;
  }

  .history-search {
    width: 100%;
    padding: 6px 10px 6px 28px;
    font-size: 12.5px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    color: var(--text);
  }

  .history-search:focus {
    outline: none;
    border-color: var(--text-secondary);
  }

  .history-tor-note {
    padding: 7px 9px;
    border-radius: 8px;
    font-size: 11.5px;
    background: var(--pop-tor-bg);
    border: 1px solid var(--pop-tor-border);
    color: var(--pop-tor-text);
  }

  .folders-section {
    padding: 8px 10px;
    border-bottom: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    gap: 5px;
    max-height: 210px;
    overflow-y: auto;
  }

  .folders-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 0 4px;
  }

  .folders-label {
    font-size: 10.5px;
    font-weight: 650;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-secondary);
  }

  .folder-add-btn {
    border: 0;
    background: transparent;
    color: var(--text-secondary);
    font-size: 11px;
    font-weight: 600;
    padding: 2px 6px;
    border-radius: 6px;
  }

  .folder-add-btn:hover {
    background: var(--bg-hover);
    color: var(--text);
  }

  .folder-create-row {
    display: flex;
    gap: 6px;
    align-items: center;
  }

  .folder-input {
    flex: 1;
    min-width: 0;
    padding: 4px 8px;
    font-size: 12px;
    border: 1px solid var(--border);
    border-radius: 7px;
    background: var(--bg-elevated);
  }

  .folder-list {
    display: flex;
    flex-direction: column;
    gap: 1px;
  }

  .folder-row-wrap {
    display: flex;
    align-items: center;
    gap: 2px;
    border-radius: 8px;
    border: 1px solid transparent;
    transition: background 0.12s ease, border-color 0.12s ease;
  }

  .folder-row-wrap.drop-target {
    background: rgba(0, 113, 227, 0.12);
    border-color: var(--accent);
  }

  .folder-row {
    flex: 1;
    min-width: 0;
    display: flex;
    align-items: center;
    gap: 7px;
    padding: 5px 8px;
    border: 0;
    border-radius: 7px;
    background: transparent;
    color: var(--text-secondary);
    font-size: 12.5px;
    font-weight: 500;
    text-align: left;
  }

  .folder-row:hover {
    background: var(--bg-hover);
    color: var(--text);
  }

  .folder-row.active {
    background: var(--bg-elevated);
    color: var(--text);
    font-weight: 600;
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.06);
  }

  .folder-ico {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
    opacity: 0.72;
  }

  .folder-count {
    margin-left: auto;
    font-size: 11px;
    color: var(--text-secondary);
    font-variant-numeric: tabular-nums;
  }

  .folder-actions {
    display: flex;
    align-items: center;
    gap: 1px;
    opacity: 0;
    padding-right: 3px;
    transition: opacity 0.12s ease;
  }

  .folder-row-wrap:hover .folder-actions {
    opacity: 1;
  }

  .history-list {
    flex: 1;
    overflow-y: auto;
    padding: 4px 8px 46px;
    display: flex;
    flex-direction: column;
    gap: 1px;
  }

  .thread-group-toggle {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    align-self: flex-start;
    margin-top: 8px;
    margin-bottom: 3px;
    padding: 4px 10px;
    border: 0;
    border-radius: 6px;
    background: transparent;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-secondary);
    cursor: pointer;
    transition: color 0.12s ease, background 0.12s ease;
  }

  .thread-group-toggle:first-child {
    margin-top: 2px;
  }

  .thread-group-toggle:hover {
    color: var(--text);
    background: var(--bg-hover);
  }

  .group-chev {
    width: 13px;
    height: 13px;
    opacity: 0.72;
    transition: transform 0.14s ease;
  }

  .thread-group-toggle.collapsed .group-chev {
    transform: rotate(-90deg);
  }

  .thread-item {
    display: flex;
    align-items: center;
    gap: 4px;
    min-height: 32px;
    padding: 4px 6px 4px 10px;
    border-radius: 8px;
    border: 1px solid transparent;
    background: transparent;
    transition: background 0.12s ease;
  }

  .thread-item.dragging-thread {
    opacity: 0.5;
  }

  .thread-item:hover,
  .thread-item.menu-open {
    background: var(--bg-hover);
  }

  .thread-item.active {
    background: color-mix(in srgb, var(--text) 7%, transparent);
  }

  .thread-main {
    flex: 1;
    min-width: 0;
    text-align: left;
    border: 0;
    background: transparent;
    padding: 2px 0;
    color: inherit;
    display: flex;
    flex-direction: column;
    gap: 2px;
    cursor: pointer;
  }

  .thread-title {
    font-size: 13.2px;
    font-weight: 420;
    line-height: 1.35;
    letter-spacing: -0.008em;
    color: var(--text);
  }

  .thread-item.active .thread-title {
    font-weight: 540;
  }

  .thread-snippet {
    font-size: 11px;
    line-height: 1.35;
    color: var(--accent);
    overflow-wrap: anywhere;
  }

  .thread-trailing {
    display: flex;
    align-items: center;
    gap: 2px;
    flex-shrink: 0;
  }

  .thread-live-dot {
    width: 7px;
    height: 7px;
    border-radius: 999px;
    background: #8b5cf6;
    margin-right: 4px;
    flex-shrink: 0;
    animation: pulseDot 1.6s ease-in-out infinite;
  }

  @keyframes pulseDot {
    0%, 100% {
      opacity: 1;
      transform: scale(1);
    }
    50% {
      opacity: 0.5;
      transform: scale(0.84);
    }
  }

  .thread-actions {
    display: flex;
    align-items: center;
    gap: 1px;
    opacity: 0;
    pointer-events: none;
    transition: opacity 0.12s ease;
  }

  .thread-item:hover .thread-actions,
  .thread-item.menu-open .thread-actions,
  .thread-item:focus-within .thread-actions {
    opacity: 1;
    pointer-events: auto;
  }

  .thread-act-btn {
    width: 24px;
    height: 24px;
    padding: 0;
    border: 0;
    border-radius: 6px;
    background: transparent;
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;
    transition: background 0.12s ease, color 0.12s ease;
  }

  .thread-act-btn svg {
    width: 14px;
    height: 14px;
  }

  .thread-act-btn.pinned {
    color: var(--text);
  }

  .thread-act-btn:hover,
  .thread-act-btn.active {
    background: color-mix(in srgb, var(--text) 8%, transparent);
    color: var(--text);
  }

  /* Floating thread overflow popover */
  .thread-popover {
    position: fixed;
    z-index: 80;
    width: 214px;
    padding: 6px;
    border-radius: 13px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    box-shadow: 0 14px 36px rgba(0, 0, 0, 0.18), 0 2px 6px rgba(0, 0, 0, 0.08);
    display: flex;
    flex-direction: column;
    gap: 1px;
  }

  .thread-pop-item {
    width: 100%;
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 7px 10px;
    border: 0;
    border-radius: 8px;
    background: transparent;
    color: var(--text);
    font-size: 13px;
    font-weight: 450;
    text-align: left;
    cursor: pointer;
    transition: background 0.1s ease;
  }

  .thread-pop-item:hover,
  .thread-pop-item.expanded {
    background: var(--bg-hover);
  }

  .thread-pop-item.danger {
    color: var(--red);
  }

  .thread-pop-item.danger:hover {
    background: rgba(220, 38, 38, 0.09);
  }

  .pop-ico {
    width: 15px;
    height: 15px;
    flex-shrink: 0;
    opacity: 0.85;
  }

  .pop-kbd {
    margin-left: auto;
    font-size: 11.5px;
    color: var(--text-secondary);
    opacity: 0.72;
    font-weight: 500;
  }

  .pop-chev {
    margin-left: auto;
    width: 13px;
    height: 13px;
    color: var(--text-secondary);
    transition: transform 0.14s ease;
  }

  .pop-chev.rotated {
    transform: rotate(90deg);
  }

  .thread-pop-sub {
    display: flex;
    flex-direction: column;
    gap: 1px;
    margin: 2px 0 4px 20px;
    padding-left: 8px;
    border-left: 1px solid var(--border);
    max-height: 160px;
    overflow-y: auto;
  }

  .thread-pop-sub-item {
    width: 100%;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 5px 8px;
    border: 0;
    border-radius: 6px;
    background: transparent;
    color: var(--text-secondary);
    font-size: 12.5px;
    text-align: left;
    cursor: pointer;
  }

  .thread-pop-sub-item:hover {
    background: var(--bg-hover);
    color: var(--text);
  }

  .thread-pop-sub-item.selected {
    color: var(--text);
    font-weight: 550;
  }

  .pop-check {
    font-size: 11.5px;
    color: var(--accent);
    flex-shrink: 0;
  }

  .thread-pop-sep {
    height: 1px;
    margin: 4px 6px;
    background: var(--border);
  }

  /* Chat Info Modal */
  .chat-info-backdrop {
    position: fixed;
    inset: 0;
    z-index: 90;
    background: rgba(0, 0, 0, 0.45);
    backdrop-filter: blur(6px);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 20px;
  }

  .chat-info-modal {
    width: min(680px, 94vw);
    max-height: min(86vh, 720px);
    display: flex;
    flex-direction: column;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: 16px;
    box-shadow: 0 22px 56px rgba(0, 0, 0, 0.28);
    overflow: hidden;
  }

  .chat-info-head {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 16px;
    padding: 20px 20px 16px 24px;
    border-bottom: 1px solid var(--border);
    flex-shrink: 0;
  }

  .chat-info-title-block {
    min-width: 0;
  }

  .chat-info-head h2 {
    margin: 0;
    font-size: 18px;
    line-height: 1.3;
    overflow-wrap: anywhere;
  }

  .chat-info-sub {
    margin: 4px 0 0;
    font-size: 12px;
    line-height: 1.45;
    color: var(--text-secondary);
  }

  .chat-info-close-btn {
    width: 30px;
    height: 30px;
    margin-top: -3px;
    margin-right: -2px;
    padding: 0;
    border-radius: 999px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    color: var(--text-secondary);
    flex-shrink: 0;
    transition: background 0.12s ease, color 0.12s ease;
  }

  .chat-info-close-btn:hover {
    color: var(--text);
    background: var(--bg-subtle);
  }

  .chat-info-close-btn svg {
    width: 15px;
    height: 15px;
    display: block;
  }

  .chat-info-body {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 18px 24px 20px;
    display: flex;
    flex-direction: column;
    gap: 18px;
  }

  .chat-info-empty {
    margin: 12px 0;
    font-size: 13px;
    color: var(--text-secondary);
  }

  .chat-info-error {
    margin: 0;
    padding: 10px 12px;
    border-radius: 9px;
    background: rgba(220, 38, 38, 0.1);
    color: var(--red);
    font-size: 13px;
  }

  .chat-info-kpis {
    display: grid;
    grid-template-columns: repeat(auto-fit, minmax(136px, 1fr));
    gap: 10px;
  }

  .chat-info-kpi {
    padding: 12px 13px;
    border-radius: 11px;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    gap: 3px;
  }

  .kpi-label {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.05em;
    color: var(--text-secondary);
  }

  .kpi-val {
    font-size: 18px;
    font-weight: 650;
    font-variant-numeric: tabular-nums;
    color: var(--text);
    line-height: 1.2;
  }

  .kpi-sub {
    font-size: 11px;
    color: var(--text-secondary);
    line-height: 1.35;
  }

  .chat-info-section {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .chat-info-section h3 {
    margin: 0;
    font-size: 11.5px;
    font-weight: 650;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-secondary);
  }

  .chat-info-model-list {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .chat-info-model-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
    padding: 10px 12px;
    border-radius: 10px;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
  }

  .model-row-main {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
  }

  .model-row-name {
    font-size: 12.5px;
    font-weight: 600;
    color: var(--text);
    overflow-wrap: anywhere;
  }

  .model-row-meta {
    font-size: 11.5px;
    color: var(--text-secondary);
  }

  .model-row-metrics {
    display: flex;
    align-items: center;
    gap: 10px;
    font-size: 12px;
    font-variant-numeric: tabular-nums;
    color: var(--text-secondary);
    flex-shrink: 0;
  }

  .chat-info-kv {
    margin: 0;
    padding: 10px 13px;
    border-radius: 10px;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
    display: grid;
    gap: 8px;
  }

  .chat-info-kv > div {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
    font-size: 12.5px;
  }

  .chat-info-kv dt {
    color: var(--text-secondary);
    font-weight: 500;
  }

  .chat-info-kv dd {
    margin: 0;
    color: var(--text);
    text-align: right;
  }

  .inline-copy-link {
    border: 0;
    background: transparent;
    padding: 0;
    color: var(--accent);
    font-size: 12px;
    cursor: pointer;
    text-decoration: underline dotted;
    text-underline-offset: 2px;
  }

  .inline-copy-link:hover {
    opacity: 0.85;
  }

  .turn-ledger-wrap {
    border: 1px solid var(--border);
    border-radius: 10px;
    overflow-x: auto;
    max-height: 220px;
    overflow-y: auto;
  }

  .turn-ledger {
    width: 100%;
    border-collapse: collapse;
    font-size: 11.8px;
  }

  .turn-ledger th {
    position: sticky;
    top: 0;
    background: var(--bg-subtle);
    color: var(--text-secondary);
    font-weight: 600;
    text-align: left;
    padding: 7px 10px;
    border-bottom: 1px solid var(--border);
    white-space: nowrap;
  }

  .turn-ledger td {
    padding: 7px 10px;
    border-bottom: 1px solid color-mix(in srgb, var(--border) 60%, transparent);
    color: var(--text);
    white-space: nowrap;
    font-variant-numeric: tabular-nums;
  }

  .turn-ledger tr:last-child td {
    border-bottom: 0;
  }

  .turn-model-cell {
    max-width: 140px;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .chat-info-footer {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 8px;
    padding: 12px 20px 16px 24px;
    border-top: 1px solid var(--border);
    flex-shrink: 0;
  }

  .icon-btn {
    width: 22px;
    height: 22px;
    padding: 0;
    border: 0;
    border-radius: 6px;
    background: transparent;
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    justify-content: center;
  }

  .icon-btn svg {
    width: 13px;
    height: 13px;
  }

  .icon-btn:hover {
    background: var(--bg-subtle);
    color: var(--text);
  }

  .icon-btn.danger:hover,
  .danger-text {
    color: var(--red);
  }

  .rename-input {
    width: 100%;
    padding: 4px 7px;
    font-size: 12.5px;
    border-radius: 7px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
  }

  .history-empty {
    padding: 20px 12px;
    font-size: 12px;
    color: var(--text-secondary);
    text-align: center;
    line-height: 1.5;
  }

  .inline-link-btn {
    border: 0;
    background: transparent;
    padding: 0 2px;
    color: var(--accent);
    font-size: inherit;
    font-weight: 600;
    text-decoration: underline;
    text-underline-offset: 2px;
  }

  .small {
    padding: 4px 10px;
    font-size: 11.5px;
  }

  /* Main Chat Canvas */
  .chat-panel {
    position: relative;
    display: flex;
    min-height: 0;
    min-width: 0;
    flex: 1;
    flex-direction: column;
    background: var(--bg);
  }

  .chat-panel.dragging {
    outline: 2px dashed rgba(124, 58, 237, 0.7);
    outline-offset: -4px;
  }

  /* Minimal Frosted-Glass Top Bar */
  .chat-topbar {
    position: absolute;
    top: 0;
    left: 0;
    right: 0;
    z-index: 15;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 8px 16px;
    min-height: 44px;
    border-bottom: 1px solid transparent;
    background: color-mix(in srgb, var(--bg) 48%, transparent);
    backdrop-filter: blur(20px) saturate(180%);
    -webkit-backdrop-filter: blur(20px) saturate(180%);
    transition: border-color 0.16s ease, background 0.16s ease;
  }

  .chat-topbar.has-messages {
    border-bottom-color: color-mix(in srgb, var(--border) 50%, transparent);
  }

  .topbar-left,
  .topbar-right {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }

  .topbar-cluster {
    display: inline-flex;
    align-items: center;
    border: 1px solid var(--border);
    border-radius: 9px;
    background: var(--bg-elevated);
    overflow: hidden;
    flex-shrink: 0;
  }

  .topbar-cluster .topbar-icon-btn {
    border: none;
    border-radius: 0;
    background: transparent;
  }

  .topbar-cluster .topbar-icon-btn + .topbar-icon-btn {
    border-left: 1px solid var(--border);
  }

  .topbar-icon-btn {
    width: 30px;
    height: 28px;
    padding: 0;
    border: 1px solid var(--border);
    border-radius: 8px;
    background: var(--bg-elevated);
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }

  .topbar-icon-btn svg {
    width: 15px;
    height: 15px;
  }

  .topbar-icon-btn:hover:not(:disabled) {
    background: var(--bg-hover);
    color: var(--text);
  }

  .topbar-icon-btn.active {
    color: var(--text);
    background: var(--bg-subtle);
  }

  .topbar-thread-title {
    font-size: 13px;
    font-weight: 580;
    letter-spacing: -0.01em;
    color: var(--text);
    max-width: 340px;
  }

  /* Mesh pill & popover: live capabilities this chat can reach */
  .mesh-wrap {
    position: relative;
    flex-shrink: 0;
  }

  .mesh-pill {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 28px;
    padding: 0 10px;
    border: 1px solid var(--border);
    border-radius: 999px;
    background: var(--bg-elevated);
    color: var(--text-secondary);
    font-size: 11.5px;
    font-weight: 560;
    white-space: nowrap;
    font-variant-numeric: tabular-nums;
  }

  .mesh-pill:hover,
  .mesh-pill.open {
    background: var(--bg-hover);
    color: var(--text);
  }

  .mesh-dot {
    width: 6px;
    height: 6px;
    border-radius: 999px;
    background: var(--green);
    box-shadow: 0 0 0 2px color-mix(in srgb, var(--green) 22%, transparent);
  }

  .mesh-pill.idle .mesh-dot {
    background: var(--text-secondary);
    box-shadow: none;
  }

  .mesh-popover {
    position: absolute;
    top: calc(100% + 6px);
    right: 0;
    width: 300px;
    max-height: min(420px, 70vh);
    overflow-y: auto;
    padding: 10px 10px 8px;
    border-radius: 12px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    box-shadow: 0 10px 28px rgba(0, 0, 0, 0.16), 0 2px 6px rgba(0, 0, 0, 0.08);
    z-index: 60;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .mesh-popover-head {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 10px;
    padding: 0 2px;
  }

  .mesh-popover-title {
    display: flex;
    flex-direction: column;
    gap: 1px;
    min-width: 0;
  }

  .mesh-popover-title strong {
    font-size: 12.5px;
    font-weight: 620;
    color: var(--text);
  }

  .mesh-popover-title span,
  .mesh-note {
    font-size: 11px;
    color: var(--text-secondary);
  }

  .mesh-note {
    margin: 0;
    padding: 0 2px;
  }

  .mesh-refresh {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    height: 24px;
    padding: 0 8px;
    border: 1px solid var(--border);
    border-radius: 7px;
    background: transparent;
    color: var(--text-secondary);
    font-size: 11px;
    font-weight: 540;
    flex-shrink: 0;
  }

  .mesh-refresh:hover:not(:disabled) {
    background: var(--bg-subtle);
    color: var(--text);
  }

  .mesh-refresh svg {
    width: 12px;
    height: 12px;
  }

  .mesh-refresh svg.spinning {
    animation: mesh-spin 0.9s linear infinite;
  }

  @keyframes mesh-spin {
    to {
      transform: rotate(360deg);
    }
  }

  .mesh-group-title {
    padding: 0 2px 3px;
    font-size: 10.5px;
    font-weight: 620;
    letter-spacing: 0.04em;
    text-transform: uppercase;
    color: var(--text-secondary);
  }

  .mesh-group-hint {
    font-weight: 500;
    letter-spacing: 0;
    text-transform: none;
  }

  .mesh-list {
    list-style: none;
    margin: 0;
    padding: 0;
    border-radius: 8px;
    background: var(--bg-subtle);
  }

  .mesh-row {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 10px;
    padding: 6px 9px;
    font-size: 12px;
  }

  .mesh-row + .mesh-row {
    border-top: 1px solid color-mix(in srgb, var(--border) 60%, transparent);
  }

  .mesh-row-label {
    color: var(--text);
    font-weight: 520;
    flex-shrink: 0;
  }

  .mesh-row-provider {
    min-width: 0;
    color: var(--text-secondary);
    font-size: 11.5px;
    text-align: right;
  }

  @media (prefers-reduced-motion: reduce) {
    .mesh-refresh svg.spinning {
      animation: none;
    }
  }

  .folder-pill {
    font-size: 11px;
    font-weight: 560;
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
    color: var(--text-secondary);
    flex-shrink: 0;
  }

  .error-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    margin-top: 44px;
    padding: 8px 16px;
    color: var(--red);
    background: rgba(220, 38, 38, 0.1);
    border-bottom: 1px solid rgba(220, 38, 38, 0.22);
    font-size: 12.5px;
    position: relative;
    z-index: 10;
  }

  .error-dismiss {
    border: 0;
    background: transparent;
    color: inherit;
    padding: 2px 6px;
    font-size: 15px;
    line-height: 1;
  }

  /* Centered Empty State (Greeting + Composer Underneath) */
  .empty-stage {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 60px clamp(16px, 4vw, 36px) 76px;
  }

  .empty-hero {
    width: 100%;
    max-width: 720px;
    display: flex;
    flex-direction: column;
    align-items: center;
    text-align: center;
  }

  .welcome-wordmark {
    margin: 0;
    font-size: clamp(32px, 4.4vw, 44px);
    font-weight: 750;
    letter-spacing: 0.08em;
    line-height: 1.1;
    color: var(--text);
  }

  .welcome-sub {
    margin: 10px 0 28px;
    max-width: 520px;
    font-size: 13.5px;
    line-height: 1.5;
    color: var(--text-secondary);
    letter-spacing: -0.005em;
  }

  .centered-composer {
    width: 100%;
    max-width: 520px;
  }

  .starter-pills {
    display: flex;
    flex-wrap: wrap;
    justify-content: center;
    gap: 7px;
    margin-top: 14px;
  }

  .starter-pill {
    padding: 5px 12px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--text-secondary);
    font-size: 12px;
    font-weight: 520;
    transition: border-color 0.14s ease, color 0.14s ease, background 0.14s ease;
  }

  .starter-pill:hover:not(:disabled) {
    background: var(--bg-elevated);
    border-color: var(--text-secondary);
    color: var(--text);
  }

  .starter-pill:disabled {
    opacity: 0.45;
    cursor: not-allowed;
  }

  .starter-pill.vision {
    color: #8b5cf6;
    border-color: rgba(139, 92, 246, 0.3);
  }

  .starter-pill.vision:hover:not(:disabled) {
    background: rgba(139, 92, 246, 0.08);
    border-color: rgba(139, 92, 246, 0.6);
  }

  /* Active Message Stream */
  .messages {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 64px clamp(16px, 4vw, 40px) 184px;
    user-select: text;
  }

  .messages-inner {
    max-width: 760px;
    width: 100%;
    margin: 0 auto;
    display: flex;
    flex-direction: column;
    gap: 24px;
  }

  .message {
    width: 100%;
    padding: 2px 0;
    border: none;
    background: transparent;
  }

  .message.user {
    width: fit-content;
    max-width: min(82%, 600px);
    align-self: flex-end;
    padding: 11px 16px;
    border: 1px solid var(--border);
    border-radius: 18px;
    background: var(--bg-elevated);
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.04);
  }

  .message-content {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font-size: 15px;
    line-height: 1.62;
    letter-spacing: -0.005em;
    -webkit-font-smoothing: antialiased;
  }

  .thinking-row {
    display: inline-flex;
    align-items: center;
    gap: 9px;
    color: var(--text-secondary);
    font-size: 13px;
    padding: 6px 0 18px;
  }

  .thinking-dots {
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }

  .thinking-dots span {
    width: 5px;
    height: 5px;
    border-radius: 999px;
    background: var(--text-secondary);
    animation: lucidPulse 1.2s ease-in-out infinite;
  }

  .thinking-dots span:nth-child(2) {
    animation-delay: 0.18s;
  }

  .thinking-dots span:nth-child(3) {
    animation-delay: 0.36s;
  }

  @keyframes lucidPulse {
    0%, 80%, 100% {
      opacity: 0.25;
      transform: scale(0.85);
    }
    40% {
      opacity: 1;
      transform: scale(1);
    }
  }

  .reply-status {
    color: var(--text-secondary);
    font-size: 12px;
    margin-top: 6px;
  }

  /* Context window: composer gauge and Compact */
  .context-gauge {
    height: 28px;
    padding: 0 8px 0 6px;
    border-radius: 999px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font-size: 11.5px;
    font-variant-numeric: tabular-nums;
    transition: background 0.14s ease, color 0.14s ease;
  }

  .context-gauge:hover {
    background: var(--bg-subtle);
    color: var(--text);
  }

  .context-gauge svg {
    width: 16px;
    height: 16px;
    flex-shrink: 0;
  }

  .context-gauge .gauge-track {
    stroke: var(--border);
  }

  .context-gauge .gauge-fill {
    stroke: currentColor;
    transition: stroke-dasharray 0.3s ease;
  }

  .context-gauge.elevated,
  .context-gauge.elevated:hover {
    color: var(--amber);
  }

  .context-gauge.critical,
  .context-gauge.critical:hover {
    color: var(--red);
  }

  .compact-chip {
    height: 28px;
    padding: 0 10px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--text);
    font-size: 12px;
    font-weight: 550;
    display: inline-flex;
    align-items: center;
    gap: 5px;
  }

  .compact-chip svg {
    width: 13px;
    height: 13px;
  }

  .compact-chip:hover:not(:disabled) {
    background: var(--bg-subtle);
  }

  .compact-chip:disabled {
    opacity: 0.6;
    cursor: default;
  }

  .context-notice {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 14px;
    border-bottom: 1px solid var(--border);
    background: var(--bg-subtle);
    font-size: 12px;
    color: var(--text-secondary);
  }

  .context-notice > svg {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
  }

  .public-pool-notice {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 14px;
    border-bottom: 1px solid rgba(217, 119, 6, 0.3);
    background: rgba(217, 119, 6, 0.12);
    font-size: 12px;
    color: var(--text);
  }

  .public-pool-notice > svg {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
    color: var(--amber);
  }

  .public-pool-notice strong {
    font-weight: 600;
  }

  .public-pool-notice-sub {
    margin-left: 6px;
    color: var(--text-secondary);
  }

  .context-notice > span {
    flex: 1;
    min-width: 0;
  }

  .context-notice-dismiss {
    width: 22px;
    height: 22px;
    padding: 0;
    border: 0;
    border-radius: 6px;
    background: transparent;
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }

  .context-notice-dismiss:hover {
    color: var(--text);
  }

  .context-notice-dismiss svg {
    width: 12px;
    height: 12px;
  }

  /* Compaction divider: the scrollback above it stays intact */
  .compaction-divider {
    display: flex;
    align-items: center;
    gap: 10px;
    margin: 6px 0 14px;
  }

  .compaction-divider::before,
  .compaction-divider::after {
    content: "";
    flex: 1;
    height: 1px;
    background: var(--border);
  }

  .compaction-toggle {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 3px 10px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--text-secondary);
    font-size: 11.5px;
    font-weight: 550;
  }

  .compaction-toggle:hover {
    color: var(--text);
    background: var(--bg-subtle);
  }

  .compaction-toggle svg {
    width: 12px;
    height: 12px;
  }

  .compaction-chevron {
    transition: transform 0.15s ease;
  }

  .compaction-toggle[aria-expanded="true"] .compaction-chevron {
    transform: rotate(90deg);
  }

  .compaction-summary {
    margin: -4px 0 18px;
    padding: 10px 13px;
    border-radius: 10px;
    border: 1px solid var(--border);
    background: var(--bg-subtle);
  }

  .compaction-summary-label {
    margin: 0 0 6px;
    font-size: 11.5px;
    color: var(--text-secondary);
  }

  .compaction-summary-text {
    white-space: pre-wrap;
    font-size: 13px;
    line-height: 1.5;
    color: var(--text);
  }

  /* Length-limit notice and context guard note */
  .length-notice {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 8px;
    padding: 6px 8px 6px 10px;
    border-radius: 9px;
    border: 1px solid var(--border);
    background: var(--bg-subtle);
    font-size: 12px;
    color: var(--text-secondary);
  }

  .length-notice > svg {
    width: 14px;
    height: 14px;
    color: var(--amber);
    flex-shrink: 0;
  }

  .length-continue-btn {
    display: inline-flex;
    align-items: center;
    gap: 3px;
    height: 24px;
    padding: 0 8px 0 10px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--bg);
    color: var(--text);
    font-size: 12px;
    font-weight: 600;
  }

  .length-continue-btn svg {
    width: 12px;
    height: 12px;
  }

  .length-continue-btn:hover:not(:disabled) {
    border-color: var(--accent);
    color: var(--accent);
  }

  .length-continue-btn:disabled {
    opacity: 0.55;
    cursor: default;
  }

  .context-note {
    display: flex;
    align-items: flex-start;
    gap: 6px;
    margin-top: 6px;
    font-size: 11.5px;
    color: var(--text-secondary);
  }

  .context-note svg {
    width: 13px;
    height: 13px;
    flex-shrink: 0;
    margin-top: 1px;
  }

  /* Chat Info: context meter */
  .context-meter {
    padding: 10px 13px;
    border-radius: 10px;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    gap: 7px;
  }

  .context-meter-head {
    display: flex;
    justify-content: space-between;
    align-items: baseline;
    gap: 12px;
    font-size: 12.5px;
    font-variant-numeric: tabular-nums;
  }

  .context-meter-head span {
    color: var(--text-secondary);
  }

  .context-meter-track {
    position: relative;
    height: 6px;
    border-radius: 999px;
    background: var(--border);
  }

  .context-meter-fill {
    position: absolute;
    top: 0;
    bottom: 0;
    left: 0;
    border-radius: inherit;
    background: var(--text-secondary);
    transition: width 0.3s ease;
  }

  .context-meter.elevated .context-meter-fill {
    background: var(--amber);
  }

  .context-meter.critical .context-meter-fill {
    background: var(--red);
  }

  .context-meter-mark {
    position: absolute;
    top: -3px;
    bottom: -3px;
    width: 1px;
    background: var(--text-secondary);
    opacity: 0.5;
  }

  .context-meter-note {
    margin: 0;
    font-size: 11.5px;
    color: var(--text-secondary);
  }

  .context-compact-row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 10px;
  }

  .context-compact-btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 28px;
    padding: 0 12px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--text);
    font-size: 12.5px;
    font-weight: 550;
  }

  .context-compact-btn svg {
    width: 13px;
    height: 13px;
  }

  .context-compact-btn:hover:not(:disabled) {
    background: var(--bg-subtle);
  }

  .context-compact-btn:disabled {
    opacity: 0.6;
    cursor: default;
  }

  @media (prefers-reduced-motion: reduce) {
    .context-gauge .gauge-fill,
    .context-meter-fill,
    .compaction-chevron {
      transition: none;
    }
  }

  /* Quiet Message Footer */
  .message-footer {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    margin-top: 8px;
    min-height: 24px;
  }

  .message-actions {
    display: flex;
    align-items: center;
    gap: 4px;
    opacity: 0;
    transition: opacity 0.14s ease;
  }

  .message:hover .message-actions,
  .message:focus-within .message-actions {
    opacity: 1;
  }

  .msg-action-btn {
    height: 24px;
    padding: 0 7px;
    border: 1px solid transparent;
    border-radius: 6px;
    background: transparent;
    color: var(--text-secondary);
    font-size: 11.5px;
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }

  .msg-action-btn svg {
    width: 13px;
    height: 13px;
  }

  .msg-action-btn:hover {
    background: var(--bg-subtle);
    color: var(--text);
  }

  .provenance-chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 2px 9px;
    border-radius: 999px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-secondary);
    font-size: 11px;
    font-weight: 520;
    opacity: 0.72;
    transition: opacity 0.14s ease, background 0.14s ease, border-color 0.14s ease;
  }

  .provenance-chip:hover {
    opacity: 1;
    background: var(--bg-subtle);
    border-color: var(--border);
    color: var(--text);
  }

  .prov-dot {
    width: 6px;
    height: 6px;
    border-radius: 999px;
    background: var(--text-secondary);
  }

  .provenance-chip.verified .prov-dot {
    background: var(--green);
  }

  .provenance-chip.unverified .prov-dot,
  .provenance-chip.public .prov-dot {
    background: var(--amber);
  }

  .prov-sep {
    opacity: 0.6;
  }

  .evidence-details {
    display: flex;
    flex-wrap: wrap;
    align-items: center;
    gap: 6px;
    margin-top: 6px;
  }

  .evidence-note {
    flex-basis: 100%;
    margin: 2px 0 0;
    color: var(--text-secondary);
    font-size: 11.5px;
    line-height: 1.45;
  }

  .evidence-copy-btn {
    padding: 3px 9px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--text-secondary);
    font-size: 11px;
    font-weight: 560;
    cursor: pointer;
    transition: color 0.14s ease, border-color 0.14s ease, background 0.14s ease;
  }

  .evidence-copy-btn:hover {
    color: var(--text);
    background: var(--bg-subtle);
  }

  .badge {
    padding: 3px 8px;
    border-radius: 999px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    color: var(--text-secondary);
    font-size: 11px;
    font-weight: 560;
  }

  .badge.verified {
    color: var(--green);
    border-color: rgba(40, 167, 69, 0.3);
    background: rgba(40, 167, 69, 0.12);
  }

  .badge.unverified {
    color: var(--amber);
    border-color: rgba(217, 119, 6, 0.3);
    background: rgba(217, 119, 6, 0.12);
  }

  .badge.public {
    color: var(--amber);
    border-color: rgba(217, 119, 6, 0.3);
    background: rgba(217, 119, 6, 0.12);
  }

  .badge.sharded {
    color: var(--hud-tx-text);
    background: rgba(14, 165, 233, 0.12);
    border-color: rgba(14, 165, 233, 0.3);
  }

  /* Rolled-Up Tool Activity & Structured Disclosure */
  .tool-rollup {
    margin-bottom: 10px;
    border: 1px solid var(--border);
    border-radius: 11px;
    background: var(--bg-elevated);
    overflow: hidden;
  }

  .tool-rollup-summary {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 7px 12px;
    font-size: 12.5px;
    color: var(--text-secondary);
    cursor: pointer;
    user-select: none;
    list-style: none;
    transition: background 0.12s ease, color 0.12s ease;
  }

  .tool-rollup-summary::-webkit-details-marker {
    display: none;
  }

  .tool-rollup-summary:hover {
    background: var(--bg-subtle);
    color: var(--text);
  }

  .tool-rollup-label {
    font-weight: 560;
    color: var(--text);
    white-space: nowrap;
  }

  .tool-rollup-detail {
    font-size: 12px;
    color: var(--text-secondary);
    min-width: 0;
  }

  .tool-rollup-chevron {
    margin-left: auto;
    width: 13px;
    height: 13px;
    flex-shrink: 0;
    color: var(--text-secondary);
    transition: transform 0.16s ease;
  }

  .tool-rollup[open] .tool-rollup-chevron {
    transform: rotate(90deg);
  }

  .tool-rollup-body {
    border-top: 1px solid var(--border);
    padding: 8px 12px 10px;
    display: flex;
    flex-direction: column;
    gap: 10px;
    background: var(--bg);
  }

  .tool-step {
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding-bottom: 10px;
    border-bottom: 1px solid var(--border);
  }

  .tool-step:last-child {
    padding-bottom: 0;
    border-bottom: none;
  }

  .tool-step-head {
    display: flex;
    align-items: center;
    gap: 7px;
    font-size: 12px;
  }

  .tool-step-name {
    font-weight: 600;
    color: var(--text);
  }

  .tool-dot {
    width: 7px;
    height: 7px;
    border-radius: 999px;
    background: var(--text-secondary);
    flex-shrink: 0;
  }

  .tool-dot.ok {
    background: var(--green);
  }

  .tool-dot.err {
    background: var(--red);
  }

  .tool-dot.run {
    background: var(--accent);
    animation: lucidPulse 1.1s ease-in-out infinite;
  }

  .tool-src {
    font-size: 11px;
    color: var(--text-secondary);
  }

  .tool-status {
    margin-left: auto;
    font-size: 10.5px;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-secondary);
  }

  .tool-kv-grid {
    display: flex;
    flex-direction: column;
    gap: 4px;
    padding: 7px 10px;
    border-radius: 8px;
    background: var(--bg-subtle);
  }

  .approval-kv {
    margin: 2px 0;
  }

  .tool-kv-row {
    display: grid;
    grid-template-columns: minmax(72px, 120px) minmax(0, 1fr);
    gap: 8px;
    font-size: 12px;
    line-height: 1.45;
    align-items: baseline;
  }

  .tool-kv-row.compact {
    font-size: 11.5px;
  }

  .tool-kv-key {
    color: var(--text-secondary);
    font-weight: 560;
    text-transform: capitalize;
    overflow-wrap: anywhere;
  }

  .tool-kv-val {
    color: var(--text);
    overflow-wrap: anywhere;
  }

  .tool-rendered-out {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .tool-item-cards {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .tool-item-card {
    padding: 7px 10px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    display: flex;
    flex-direction: column;
    gap: 3px;
  }

  .tool-item-title {
    font-size: 12px;
    font-weight: 600;
    color: var(--text);
  }

  .tool-text-out {
    padding: 7px 10px;
    border-radius: 8px;
    background: var(--bg-subtle);
    color: var(--text-secondary);
    font-size: 12px;
    line-height: 1.5;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    max-height: 220px;
    overflow-y: auto;
  }

  .tool-more-btn {
    align-self: flex-start;
    padding: 2px 8px;
    border: 0;
    background: transparent;
    color: var(--accent);
    font-size: 11.5px;
    font-weight: 560;
  }

  .tool-more-btn:hover {
    background: var(--bg-subtle);
  }

  .approval-card {
    align-self: flex-start;
    width: min(560px, 100%);
    padding: 13px 15px;
    border-radius: 14px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    box-shadow: var(--shadow);
    display: flex;
    flex-direction: column;
    gap: 9px;
  }

  .mcp-input-card {
    font-size: 13px;
    overflow-wrap: anywhere;
  }

  .mcp-fields {
    max-height: min(42vh, 460px);
    overflow-y: auto;
    padding: 3px;
  }

  .mcp-label {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    align-items: baseline;
  }

  .mcp-input-card fieldset {
    margin: 0;
    padding: 0;
    min-width: 0;
    border: 0;
  }

  .mcp-input-card fieldset + fieldset {
    margin-top: 15px;
  }

  .mcp-input-card legend {
    padding: 0;
    white-space: pre-wrap;
    font-weight: 560;
  }

  .mcp-input-card label {
    display: flex;
    flex-direction: column;
    gap: 4px;
    margin-top: 10px;
  }

  .mcp-input-card label:has(input[type="checkbox"]) {
    display: grid;
    grid-template-columns: auto 1fr;
  }

  .mcp-input-card input[type="checkbox"] {
    grid-area: 1 / 1 / span 2;
    align-self: start;
    accent-color: var(--accent);
  }

  .mcp-input-card select {
    min-width: 0;
    padding: 8px 11px;
    font: inherit;
    color: inherit;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: var(--radius-sm);
  }

  .spillover-card {
    border-color: rgba(217, 119, 6, 0.45);
  }

  .spillover-title {
    display: inline-flex;
    align-items: flex-start;
    gap: 7px;
  }

  .spillover-title svg {
    width: 16px;
    height: 16px;
    flex-shrink: 0;
    margin-top: 1px;
    fill: none;
    stroke: var(--amber);
    stroke-width: 1.5;
    stroke-linecap: round;
    stroke-linejoin: round;
  }

  .spillover-card code {
    font-size: 11px;
  }

  .spillover-input {
    font-size: 12px;
    color: var(--text-secondary);
  }

  .approval-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: 13.5px;
  }

  .approval-head div {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .approval-args {
    display: flex;
    flex-direction: column;
    gap: 5px;
    min-width: 0;
  }

  .approval-args-head {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
    font-size: 11px;
    font-weight: 560;
    letter-spacing: 0.03em;
    text-transform: uppercase;
    color: var(--text-secondary);
  }

  .approval-hidden-badge {
    padding: 1px 7px;
    border-radius: 999px;
    border: 1px solid rgba(217, 119, 6, 0.45);
    background: rgba(217, 119, 6, 0.1);
    color: var(--amber);
    font-size: 10.5px;
    letter-spacing: 0;
    text-transform: none;
  }

  /* The complete arguments, exactly as they will run, never cut. Line breaks
     inside values read as \n, so a soft wrap can't pass for one. */
  .approval-json {
    margin: 0;
    padding: 8px 10px;
    border-radius: 8px;
    background: var(--bg-subtle);
    color: var(--text);
    font-size: 11.5px;
    line-height: 1.5;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    overflow-y: auto;
    max-height: 240px;
  }

  .approval-json:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 1px;
  }

  .approval-actions {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
  }

  .approval-warning-box {
    display: flex;
    flex-direction: column;
    gap: 9px;
    padding: 10px 12px;
    border-radius: 10px;
    border: 1px solid rgba(217, 119, 6, 0.45);
    background: rgba(217, 119, 6, 0.1);
  }

  .approval-warning-text {
    margin: 0;
    font-size: 12px;
    line-height: 1.48;
    color: var(--text);
  }

  .warning-text {
    color: var(--amber);
  }

  button.confirm-always-btn {
    border: 1px solid #92400e;
    background: #b45309;
    color: #ffffff;
    font-weight: 600;
  }

  button.confirm-always-btn:hover:not(:disabled) {
    background: #92400e;
    border-color: #78350f;
    color: #ffffff;
  }

  /* Composer Dock (Active Thread — floats over scrolling stream with air gap above glass footer) */
  .composer-dock {
    position: absolute;
    left: 0;
    right: 0;
    bottom: 30px;
    width: 100%;
    max-width: 792px;
    margin: 0 auto;
    padding: 0 clamp(12px, 3vw, 24px) 26px;
    pointer-events: none;
    z-index: 14;
  }

  .composer-dock > :global(*) {
    pointer-events: auto;
  }

  .jump-bottom-btn {
    position: absolute;
    top: -42px;
    left: 50%;
    transform: translateX(-50%);
    width: 32px;
    height: 32px;
    padding: 0;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    color: var(--text);
    box-shadow: 0 4px 14px rgba(0, 0, 0, 0.16);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    z-index: 5;
  }

  .jump-bottom-btn svg {
    width: 15px;
    height: 15px;
  }

  /* EDWARD-Style Progressive Disclosure Composer Card */
  .composer-card {
    width: 100%;
    border: 1px solid var(--border);
    border-radius: 18px;
    background: color-mix(in srgb, var(--bg-elevated) 90%, transparent);
    backdrop-filter: blur(16px) saturate(150%);
    -webkit-backdrop-filter: blur(16px) saturate(150%);
    box-shadow: 0 2px 14px rgba(0, 0, 0, 0.06);
    overflow: hidden;
    transition: border-color 0.16s ease, box-shadow 0.16s ease;
  }

  .composer-card:focus-within {
    border-color: rgba(128, 128, 138, 0.42);
    box-shadow: 0 6px 24px rgba(0, 0, 0, 0.1);
  }

  .composer-card.expanded {
    border-radius: 16px;
  }

  .composer-main-row {
    display: flex;
    align-items: flex-end;
    gap: 10px;
    padding: 10px 12px;
    min-height: 52px;
  }

  .hidden-file-input {
    display: none;
  }

  .tray-toggle-btn {
    position: relative;
    width: 30px;
    height: 30px;
    padding: 0;
    border-radius: 8px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
    transition: background 0.14s ease, border-color 0.14s ease, color 0.14s ease;
  }

  .tray-toggle-btn:hover {
    background: var(--bg-subtle);
    color: var(--text);
  }

  .tray-toggle-btn.open {
    border-color: var(--border);
    background: var(--bg-subtle);
    color: var(--text);
  }

  .tray-toggle-btn svg {
    width: 15px;
    height: 15px;
    transition: transform 0.18s ease;
  }

  .tray-toggle-btn.open svg {
    transform: rotate(180deg);
  }

  .tray-active-dot {
    position: absolute;
    top: 5px;
    right: 5px;
    width: 5px;
    height: 5px;
    border-radius: 999px;
    background: var(--accent);
  }

  textarea {
    flex: 1;
    min-width: 0;
    min-height: 24px;
    max-height: 200px;
    height: 24px;
    resize: none;
    border: none;
    background: transparent;
    color: var(--text);
    padding: 4px 0;
    margin: 0;
    font: inherit;
    font-size: 14.5px;
    line-height: 1.5;
    box-shadow: none;
    overflow-y: auto;
  }

  textarea::placeholder {
    color: var(--text-secondary);
    opacity: 0.78;
  }

  textarea:focus {
    outline: none;
    box-shadow: none;
  }

  .composer-right {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-shrink: 0;
  }

  .inline-model-picker {
    position: relative;
    display: inline-flex;
    align-items: center;
    gap: 6px;
    max-width: 210px;
    height: 28px;
    padding: 0 9px;
    border-radius: 8px;
    border: 1px solid transparent;
    color: var(--text-secondary);
    font-size: 12px;
    font-weight: 560;
    letter-spacing: -0.005em;
    cursor: pointer;
    transition: background 0.14s ease, color 0.14s ease, border-color 0.14s ease;
  }

  .inline-model-picker:hover {
    background: var(--bg-subtle);
    border-color: var(--border);
    color: var(--text);
  }

  .inline-model-picker.loading {
    border-color: color-mix(in srgb, var(--accent) 42%, var(--border));
    background: color-mix(in srgb, var(--accent) 7%, transparent);
    color: var(--text);
  }

  .inline-model-picker select {
    position: absolute;
    inset: 0;
    width: 100%;
    height: 100%;
    opacity: 0;
    cursor: pointer;
    font-size: 13px;
  }

  .inline-model-label {
    pointer-events: none;
  }

  .model-chevron {
    width: 12px;
    height: 12px;
    opacity: 0.7;
    flex-shrink: 0;
    pointer-events: none;
  }

  .model-vision-dot {
    width: 6px;
    height: 6px;
    border-radius: 999px;
    background: #8b5cf6;
    flex-shrink: 0;
    pointer-events: none;
  }

  .model-loading-dot {
    width: 6px;
    height: 6px;
    border-radius: 999px;
    background: var(--accent);
    flex-shrink: 0;
    pointer-events: none;
    animation: model-pulse 1.1s ease-in-out infinite;
  }

  @keyframes model-pulse {
    0%, 100% {
      opacity: 0.35;
      transform: scale(0.85);
    }
    50% {
      opacity: 1;
      transform: scale(1.15);
    }
  }

  .send-circle-btn {
    width: 32px;
    height: 32px;
    padding: 0;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: transparent;
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
    transition: background 0.14s ease, color 0.14s ease, border-color 0.14s ease, transform 0.12s ease;
  }

  .send-circle-btn svg {
    width: 16px;
    height: 16px;
  }

  .send-circle-btn.ready {
    background: var(--text);
    border-color: var(--text);
    color: var(--bg-elevated);
  }

  .send-circle-btn.ready:hover:not(:disabled) {
    opacity: 0.88;
    background: var(--text);
    transform: translateY(-0.5px);
  }

  .send-circle-btn.stop-mode {
    background: var(--text);
    border-color: var(--text);
    color: var(--bg-elevated);
  }

  .send-circle-btn.stop-mode:hover:not(:disabled) {
    background: var(--red);
    border-color: var(--red);
    color: #ffffff;
  }

  /* Expanded Composer Tray */
  .composer-tray {
    display: flex;
    align-items: center;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 8px;
    padding: 8px 12px 10px;
    border-top: 1px solid var(--border);
  }

  .tray-left,
  .tray-right {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 6px;
  }

  .tray-icon-btn {
    position: relative;
    width: 30px;
    height: 28px;
    padding: 0;
    border: 1px solid transparent;
    border-radius: 8px;
    background: transparent;
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    justify-content: center;
  }

  .tray-icon-btn svg {
    width: 15px;
    height: 15px;
  }

  .tray-icon-btn:hover:not(:disabled) {
    background: var(--bg-subtle);
    color: var(--text);
  }

  .tray-icon-btn.active {
    background: var(--bg-subtle);
    border-color: var(--border);
    color: var(--text);
  }

  .tray-badge {
    position: absolute;
    top: -3px;
    right: -4px;
    min-width: 14px;
    height: 14px;
    padding: 0 3.5px;
    border-radius: 999px;
    background: var(--accent);
    color: #ffffff;
    font-size: 9.5px;
    font-weight: 700;
    line-height: 14px;
    text-align: center;
  }

  .tray-dot-indicator {
    position: absolute;
    top: 4px;
    right: 4px;
    width: 5px;
    height: 5px;
    border-radius: 999px;
    background: var(--accent);
  }

  .tray-status-chip {
    height: 26px;
    padding: 0 8px;
    border-radius: 999px;
    border: 1px solid var(--border);
    font-size: 11px;
    font-weight: 560;
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }

  .tray-status-chip.skill {
    color: var(--text);
    background: var(--bg-subtle);
  }

  .tray-status-icon {
    width: 28px;
    height: 28px;
    padding: 0;
    border-radius: 999px;
    border: 1px solid transparent;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }

  .tray-status-icon svg {
    width: 14px;
    height: 14px;
  }

  .tray-status-icon.vision {
    color: #8b5cf6;
    background: rgba(139, 92, 246, 0.13);
    border-color: rgba(139, 92, 246, 0.28);
  }

  .tray-status-icon.muted {
    color: var(--text-secondary);
    background: var(--bg-subtle);
    border-color: var(--border);
  }

  .tray-status-icon.muted:hover:not(:disabled) {
    color: #8b5cf6;
    border-color: rgba(139, 92, 246, 0.45);
  }

  .tray-status-icon.sharded {
    color: var(--hud-tx-text);
    background: rgba(14, 165, 233, 0.13);
    border-color: rgba(14, 165, 233, 0.28);
  }

  /* Attached Images Inside Composer & Messages */
  .vision-switch-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 8px 14px;
    border-bottom: 1px solid var(--border);
    background: rgba(124, 58, 237, 0.08);
    font-size: 12px;
    color: var(--text);
  }

  .pending-images {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    padding: 10px 12px 8px;
    border-bottom: 1px solid var(--border);
    background: var(--bg-subtle);
  }

  .pending-thumb {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 4px 7px 4px 4px;
    border-radius: 10px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    max-width: 215px;
  }

  .pending-thumb-preview {
    padding: 0;
    border: none;
    background: transparent;
    flex-shrink: 0;
  }

  .pending-thumb-preview img {
    width: 40px;
    height: 40px;
    object-fit: cover;
    border-radius: 6px;
    display: block;
  }

  .pending-thumb-meta {
    display: flex;
    flex-direction: column;
    min-width: 0;
    font-size: 11.5px;
    line-height: 1.3;
  }

  .pending-thumb-size {
    color: var(--text-secondary);
    font-size: 10.5px;
  }

  .pending-remove {
    width: 20px;
    height: 20px;
    padding: 0;
    background: transparent;
    border: none;
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }

  .pending-remove svg {
    width: 12px;
    height: 12px;
  }

  .pending-remove:hover {
    color: var(--red);
  }

  .message-images {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin: 0 0 8px;
  }

  /* Audio & PDF attachments: composer pills and read-only message chips */
  .pending-files {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    padding: 8px 12px;
    border-bottom: 1px solid var(--border);
    background: var(--bg-subtle);
  }

  .file-pill,
  .file-chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    min-width: 0;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    font-size: 11.5px;
    line-height: 1.2;
    color: var(--text);
  }

  .file-pill {
    max-width: 260px;
    padding: 3px 3px 3px 9px;
  }

  .file-chip {
    max-width: 240px;
    padding: 3px 9px;
  }

  .file-chip.unavailable {
    color: var(--text-secondary);
    border-style: dashed;
  }

  .file-icon {
    width: 13px;
    height: 13px;
    flex-shrink: 0;
    color: var(--accent);
  }

  .file-chip.unavailable .file-icon {
    color: var(--text-secondary);
  }

  .file-pill-name,
  .file-chip-name {
    min-width: 0;
    font-weight: 520;
  }

  .file-pill-size,
  .file-chip-ref {
    flex-shrink: 0;
    color: var(--text-secondary);
    font-size: 10.5px;
    font-variant-numeric: tabular-nums;
  }

  .file-pill-remove {
    width: 20px;
    height: 20px;
    padding: 0;
    border: none;
    border-radius: 999px;
    background: transparent;
    color: var(--text-secondary);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }

  .file-pill-remove svg {
    width: 11px;
    height: 11px;
  }

  .file-pill-remove:hover:not(:disabled) {
    color: var(--red);
    background: var(--bg-subtle);
  }

  .message-files {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin: 0 0 8px;
  }

  .message-image-btn {
    padding: 0;
    border: 1px solid var(--border);
    border-radius: 10px;
    overflow: hidden;
    background: var(--bg-subtle);
    cursor: zoom-in;
  }

  .message-image-btn img {
    display: block;
    max-width: 240px;
    max-height: 180px;
    object-fit: cover;
  }

  /* Drag Overlay & Lightbox */
  .drop-overlay {
    position: absolute;
    inset: 0;
    z-index: 25;
    display: flex;
    align-items: center;
    justify-content: center;
    background: rgba(15, 23, 42, 0.58);
    backdrop-filter: blur(4px);
    pointer-events: none;
  }

  .drop-card {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 8px;
    padding: 24px 32px;
    border-radius: 16px;
    border: 1.5px dashed rgba(139, 92, 246, 0.75);
    background: var(--bg-elevated);
    color: var(--text);
    text-align: center;
    box-shadow: var(--shadow);
  }

  .drop-card span {
    font-size: 12.5px;
    color: var(--text-secondary);
  }

  .drop-icon {
    width: 34px;
    height: 34px;
    color: #8b5cf6;
  }

  .lightbox-backdrop {
    position: fixed;
    inset: 0;
    z-index: 60;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 24px;
    background: rgba(0, 0, 0, 0.78);
    backdrop-filter: blur(4px);
  }

  .lightbox-frame {
    display: flex;
    flex-direction: column;
    align-items: flex-end;
    gap: 10px;
    max-width: 92vw;
    max-height: 90vh;
  }

  .lightbox-frame img {
    max-width: 90vw;
    max-height: 82vh;
    border-radius: 10px;
    box-shadow: 0 20px 60px rgba(0, 0, 0, 0.5);
    object-fit: contain;
  }

  .lightbox-close {
    background: var(--bg-elevated);
  }

  .truncate {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .composer-card-anchor {
    position: relative;
    width: 100%;
  }

  .agency-popover {
    position: absolute;
    left: 0;
    right: 0;
    bottom: calc(100% + 8px);
    z-index: 40;
    border: 1px solid var(--border);
    border-radius: 14px;
    background: var(--bg-elevated);
    box-shadow: 0 12px 34px rgba(0, 0, 0, 0.28);
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }

  .agency-popover-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 8px 12px 6px;
    border-bottom: 1px solid var(--border);
    font-size: 10.5px;
    font-weight: 700;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-muted);
  }

  .agency-popover-list {
    max-height: 260px;
    overflow-y: auto;
    padding: 6px;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .agency-opt {
    width: 100%;
    border: 0;
    background: transparent;
    text-align: left;
    padding: 7px 10px;
    border-radius: 9px;
    color: var(--text-primary);
    display: flex;
    flex-direction: column;
    gap: 2px;
    cursor: pointer;
  }

  .agency-opt:hover,
  .agency-opt.selected {
    background: var(--bg-hover, rgba(128, 128, 140, 0.14));
  }

  .agency-opt.selected {
    box-shadow: inset 0 0 0 1px color-mix(in srgb, var(--accent, #e00000) 45%, var(--border));
  }

  .agency-opt-top {
    display: flex;
    align-items: center;
    gap: 7px;
    min-width: 0;
    flex-wrap: wrap;
  }

  .agency-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex: 0 0 auto;
    background: var(--accent, #e00000);
  }

  .agency-opt-name {
    font-size: 12.5px;
    font-weight: 650;
  }

  .agency-opt-slug {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 11px;
    color: var(--accent, #ff4d4d);
  }

  .agency-opt-div {
    margin-left: auto;
    font-size: 10px;
    font-weight: 600;
    color: var(--text-muted);
    padding: 1px 6px;
    border-radius: 999px;
    border: 1px solid var(--border);
  }

  .agency-opt-vibe {
    font-size: 11.5px;
    color: var(--text-muted);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  /* The new-chat hero centers its text; these lists and forms read left to right. */
  .mcp-popover {
    text-align: left;
  }

  .mcp-group-label {
    padding: 6px 10px 2px;
    font-size: 10px;
    font-weight: 700;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-muted);
  }

  .mcp-popover .agency-opt:disabled {
    opacity: 0.55;
    cursor: default;
  }

  .mcp-form {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 10px 12px 12px;
  }

  .mcp-field {
    display: flex;
    flex-direction: column;
    gap: 4px;
    font-size: 12px;
  }

  .mcp-field-label {
    font-weight: 600;
    color: var(--text-primary);
  }

  .mcp-field input {
    font: inherit;
    padding: 6px 8px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--bg-primary);
    color: var(--text-primary);
  }

  .mcp-form-hint {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 11px;
    color: var(--text-muted);
    overflow-wrap: anywhere;
  }

  .mcp-form-problem {
    font-size: 12px;
    color: var(--red);
  }

  .mcp-form-actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
  }

  .mcp-pill-loading {
    padding: 3px 9px;
    color: var(--text-secondary);
    border-style: dashed;
  }

  .agency-popover-empty {
    padding: 14px 10px;
    text-align: center;
    font-size: 12px;
    color: var(--text-muted);
  }

  .agency-popover-foot {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 6px 12px;
    border-top: 1px solid var(--border);
    font-size: 10.5px;
    color: var(--text-muted);
    background: color-mix(in srgb, var(--bg-primary) 70%, transparent);
  }

  .agency-chip-bar {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 8px 12px 0;
  }

  .agency-chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 3px 6px 3px 9px;
    border-radius: 999px;
    font-size: 12px;
    font-weight: 600;
    color: var(--text-primary);
    background: var(--bg-primary);
    border: 1px solid color-mix(in srgb, var(--accent, #e00000) 40%, var(--border));
  }

  .agency-chip-slug {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 11px;
    font-weight: 500;
    color: var(--text-muted);
  }

  .agency-chip-remove {
    width: 18px;
    height: 18px;
    border: 0;
    border-radius: 50%;
    padding: 0;
    background: transparent;
    color: var(--text-muted);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    cursor: pointer;
  }

  .agency-chip-remove:hover {
    background: var(--border);
    color: var(--text-primary);
  }

  .agency-chip-remove svg {
    width: 12px;
    height: 12px;
  }

  .tray-dollar-glyph {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 14px;
    font-weight: 700;
    line-height: 1;
  }

  @media (max-width: 640px) {
    .history-sidebar {
      width: 204px;
    }

    .inline-model-picker {
      max-width: 120px;
    }
  }
</style>
