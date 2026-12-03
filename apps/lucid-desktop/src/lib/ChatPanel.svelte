<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { lucidApi, type TelemetryPayload } from "./api";
  import {
    chatHistoryApi,
    newUuid,
    streamChatMessage,
    toolsHubApi,
    type ChatEvidence,
    type ChatHistoryConfig,
    type ChatRequestMessage,
    type ChatThreadSummary,
    type ChatToolCall,
    type StoredChatMessage,
    type ToolsHubSnapshot,
  } from "./chatClient";
  import RichMessage from "./RichMessage.svelte";
  import ToolsHubModal from "./ToolsHubModal.svelte";

  const MAX_TOOL_ROUNDS = 6;
  const MAX_PENDING_IMAGES = 4;
  const ALLOWED_IMAGE_MIMES = new Set([
    "image/png",
    "image/jpeg",
    "image/webp",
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

  interface ToolCallActivity {
    id: string;
    name: string;
    arguments: unknown;
    source: string;
    status: "pending" | "running" | "done" | "denied" | "error";
    output?: string;
  }

  interface PendingApproval {
    call: ChatToolCall;
    displayName: string;
    source: string;
    resolve: (decision: "once" | "session" | "deny") => void;
  }

  interface ChatMessage extends ChatRequestMessage {
    inHistory: boolean;
    evidence?: ChatEvidence | null;
    shardSummary?: string | null;
    status?: "streaming" | "complete" | "stopped" | "interrupted";
    statusMessage?: string | null;
    toolActivities?: ToolCallActivity[];
  }

  interface Props {
    models: string[];
    visionModels?: string[];
    initialModel?: string | null;
    onCopy: (text: string, label: string) => Promise<void>;
    onClose?: () => void;
    bare?: boolean;
    consumerMode?: boolean;
    torActive?: boolean;
  }

  let {
    models,
    visionModels = [],
    initialModel = null,
    onCopy,
    onClose,
    bare = false,
    consumerMode = false,
    torActive = false,
  }: Props = $props();

  let selectedModel = $state("");
  let initializedModel = $state(false);
  let messages = $state<ChatMessage[]>([]);
  let draft = $state("");
  let localOnly = $state(false);
  let busy = $state(false);
  let stopping = $state(false);
  let error = $state<string | null>(null);
  let messageList: HTMLDivElement;
  let followReply = true;
  let activeRequest: AbortController | undefined;
  let destroyed = false;
  let telemetry = $state<TelemetryPayload | null>(null);

  // Opt-in local searchable history & folders state
  let historyOpen = $state(true);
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
  let movingThreadId = $state<string | null>(null);
  let lastAppliedInitialModel = $state<string | null>(null);

  // GUI Tools, Skills & MCP Hub state
  let toolsHub = $state<ToolsHubSnapshot | null>(null);
  let showToolsModal = $state(false);
  let pendingApproval = $state<PendingApproval | null>(null);
  let sessionApprovedTools = $state<Set<string>>(new Set());

  // Multimodal image attachment state
  let pendingImages = $state<PendingImage[]>([]);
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

  async function prepareImageFile(file: File): Promise<PendingImage> {
    const mime = (file.type || "").toLowerCase();
    if (!ALLOWED_IMAGE_MIMES.has(mime)) {
      throw new Error(
        `Unsupported file "${file.name || "attachment"}". Allowed image types: PNG, JPEG, WebP, GIF.`,
      );
    }
    if (file.size > MAX_RAW_UPLOAD_BYTES) {
      throw new Error(`Image "${file.name || "screenshot"}" exceeds the 20 MB limit.`);
    }

    const rawDataUrl = await readFileAsDataUrl(file);
    const img = await loadImageElement(rawDataUrl);
    let width = img.naturalWidth || img.width;
    let height = img.naturalHeight || img.height;

    // Keep original bytes when already small & crisp (also preserves GIF frames).
    if (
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

    const attempts: Array<{ maxDim: number; quality: number }> = [
      { maxDim: 1280, quality: 0.84 },
      { maxDim: 1024, quality: 0.76 },
      { maxDim: 840, quality: 0.68 },
      { maxDim: 680, quality: 0.58 },
    ];

    let bestUrl = rawDataUrl;
    let bestW = width;
    let bestH = height;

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
      bestUrl = encoded;
      bestW = targetW;
      bestH = targetH;
      if (encoded.length <= TARGET_MAX_IMAGE_CHARS) {
        break;
      }
    }

    return {
      id: newUuid(),
      name: file.name || "screenshot.jpg",
      dataUrl: bestUrl,
      width: bestW,
      height: bestH,
      kb: Math.max(1, Math.round((bestUrl.length * 0.75) / 1024)),
    };
  }

  async function attachImageFiles(files: File[]) {
    if (files.length === 0 || busy) return;
    error = null;
    const remaining = MAX_PENDING_IMAGES - pendingImages.length;
    if (remaining <= 0) {
      error = `At most ${MAX_PENDING_IMAGES} images can be attached to one message.`;
      return;
    }
    const batch = files.slice(0, remaining);
    const added: PendingImage[] = [];
    for (const file of batch) {
      try {
        added.push(await prepareImageFile(file));
      } catch (err) {
        error = err instanceof Error ? err.message : String(err);
      }
    }
    if (added.length > 0) {
      pendingImages = [...pendingImages, ...added];
    }
    if (files.length > remaining && !error) {
      error = `Attached the first ${remaining} images (limit ${MAX_PENDING_IMAGES} per message).`;
    }
  }

  function removePendingImage(id: string) {
    pendingImages = pendingImages.filter((img) => img.id !== id);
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
      void attachImageFiles(files);
    }
  }

  function handlePaste(event: ClipboardEvent) {
    const items = Array.from(event.clipboardData?.items ?? []);
    const imageFiles: File[] = [];
    for (const item of items) {
      if (item.kind === "file" && item.type.startsWith("image/")) {
        const file = item.getAsFile();
        if (file) imageFiles.push(file);
      }
    }
    if (imageFiles.length > 0) {
      event.preventDefault();
      void attachImageFiles(imageFiles);
    }
  }

  function handleFileInputChange(event: Event) {
    const input = event.currentTarget as HTMLInputElement;
    const files = Array.from(input.files ?? []);
    input.value = "";
    if (files.length > 0) {
      void attachImageFiles(files);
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

  function formatRelativeTime(ms: number): string {
    const diffSec = Math.max(0, Math.floor((Date.now() - ms) / 1000));
    if (diffSec < 60) return "just now";
    if (diffSec < 3600) return `${Math.floor(diffSec / 60)}m ago`;
    if (diffSec < 86400) return `${Math.floor(diffSec / 3600)}h ago`;
    return `${Math.floor(diffSec / 86400)}d ago`;
  }

  async function refreshTelemetry() {
    try {
      const next = await lucidApi.getTelemetry();
      if (!destroyed) telemetry = next;
    } catch {
      // Telemetry is advisory metadata; never block chat.
    }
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

  const unfiledCount = $derived(threads.filter((t) => !t.folder).length);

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
    movingThreadId = null;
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

  async function refreshToolsHub() {
    try {
      const next = await toolsHubApi.get();
      if (!destroyed) toolsHub = next;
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
  const effectiveTorLocked = $derived(torActive || historyConfig.tor_locked);

  onMount(() => {
    void refreshTelemetry();
    void refreshHistory();
    void refreshToolsHub();
  });

  onDestroy(() => {
    destroyed = true;
    if (searchTimer) clearTimeout(searchTimer);
    if (pendingApproval) {
      pendingApproval.resolve("deny");
      pendingApproval = null;
    }
    activeRequest?.abort();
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
    } else if (selectedModel && !models.includes(selectedModel)) {
      selectedModel = models[0] ?? "";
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
    void pendingApproval;
    if (!messageList || !followReply) return;

    const frame = requestAnimationFrame(() => {
      if (followReply) messageList.scrollTop = messageList.scrollHeight;
    });
    return () => cancelAnimationFrame(frame);
  });

  function trackScroll() {
    followReply = messageList.scrollHeight - messageList.scrollTop - messageList.clientHeight <= 48;
  }

  function handleSearchInput(value: string) {
    searchQuery = value;
    if (searchTimer) clearTimeout(searchTimer);
    searchTimer = setTimeout(() => {
      void refreshHistory();
    }, 150);
  }

  async function toggleSaveHistory(nextEnabled: boolean) {
    try {
      historyConfig = await chatHistoryApi.setEnabled(nextEnabled);
      if (nextEnabled && messages.some((m) => m.inHistory)) {
        await persistCurrentThread();
      }
      await refreshHistory();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }

  async function persistCurrentThread() {
    if (!historyConfig.enabled || effectiveTorLocked) return;
    const persistable = messages.filter((m) => m.inHistory);
    if (persistable.length === 0) return;

    const storedMessages: StoredChatMessage[] = persistable.map((m) => ({
      role: m.role,
      content: m.content,
      images: m.images && m.images.length > 0 ? m.images : undefined,
      in_history: true,
      evidence: m.evidence
        ? {
            routed_via: m.evidence.routed_via,
            receipt_verified: m.evidence.receipt_verified,
            trust_label: m.evidence.trust_label,
          }
        : null,
      shard_summary: m.shardSummary ?? null,
      tool_calls: (m.toolActivities ?? []).map((t) => ({
        id: t.id,
        name: t.name,
        arguments: t.arguments,
        source: t.source,
        status: t.status,
        output: t.output ?? null,
      })),
    }));

    try {
      const saved = await chatHistoryApi.saveThread({
        id: currentThreadId,
        title: currentThreadTitle,
        model: selectedModel || "unknown",
        folder: currentThreadFolder,
        pinned: currentThreadPinned,
        created_at_ms: currentThreadCreatedAt,
        updated_at_ms: Date.now(),
        messages: storedMessages,
      });
      if (!destroyed) {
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

  async function openThread(threadId: string) {
    if (busy) return;
    try {
      const loaded = await chatHistoryApi.loadThread(threadId);
      currentThreadId = loaded.id;
      currentThreadTitle = loaded.title;
      currentThreadFolder = loaded.folder ?? null;
      currentThreadPinned = Boolean(loaded.pinned);
      currentThreadCreatedAt = loaded.created_at_ms;
      if (loaded.model && models.includes(loaded.model)) {
        selectedModel = loaded.model;
      }
      messages = loaded.messages.map((m) => ({
        role: (m.role as ChatMessage["role"]) || "assistant",
        content: m.content,
        images: m.images && m.images.length > 0 ? m.images : undefined,
        inHistory: true,
        status: "complete",
        evidence: m.evidence
          ? {
              routed_via: (m.evidence.routed_via as ChatEvidence["routed_via"]) ?? null,
              receipt_verified: m.evidence.receipt_verified ?? null,
              trust_label: (m.evidence.trust_label as ChatEvidence["trust_label"]) ?? null,
            }
          : null,
        shardSummary: m.shard_summary ?? null,
        toolActivities: (m.tool_calls ?? []).map((t) => ({
          id: t.id,
          name: t.name,
          arguments: t.arguments,
          source: t.source ?? "Tool",
          status: (t.status as ToolCallActivity["status"]) ?? "done",
          output: t.output ?? undefined,
        })),
      }));
      error = null;
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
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

  async function wipeAllHistory() {
    try {
      await chatHistoryApi.clearAll();
      threads = [];
      folders = [];
      selectedFolder = "__all__";
      await refreshHistory();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }

  function startNewChat() {
    if (busy) return;
    messages = [];
    pendingImages = [];
    error = null;
    currentThreadId = newUuid();
    currentThreadTitle = "";
    currentThreadFolder =
      selectedFolder !== "__all__" && selectedFolder !== "__unfiled__" ? selectedFolder : null;
    currentThreadPinned = false;
    currentThreadCreatedAt = 0;
    sessionApprovedTools = new Set();
  }

  function stop() {
    if (pendingApproval) {
      pendingApproval.resolve("deny");
      pendingApproval = null;
    }
    if (!activeRequest) return;
    stopping = true;
    activeRequest.abort();
  }

  function requestToolApproval(
    call: ChatToolCall,
    displayName: string,
    source: string,
  ): Promise<"once" | "session" | "deny"> {
    return new Promise((resolve) => {
      pendingApproval = {
        call,
        displayName,
        source,
        resolve: (decision) => {
          pendingApproval = null;
          resolve(decision);
        },
      };
    });
  }

  function resolvePromptAndSkills(rawInput: string): {
    userContent: string;
    systemPrompt: string | null;
    activeTools: unknown[];
  } {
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

    const systemPrompt =
      activeSkills.length > 0
        ? activeSkills
            .map((s) => `[Skill: ${s.name}]\n${s.instructions.trim()}`)
            .join("\n\n")
        : null;

    const activeTools = (hub?.active_tool_definitions ?? []).map((t) => t.definition);
    return { userContent, systemPrompt, activeTools };
  }

  async function send() {
    const attached = pendingImages.map((img) => img.dataUrl);
    const rawContent = draft.trim() || (attached.length > 0 ? "Analyze this image." : "");
    if (!rawContent || !selectedModel || busy) return;
    if (attached.length > 0 && !selectedSupportsVision) {
      error = firstVisionModel
        ? `Selected model is text-only. Switch to ${firstVisionModel} to analyze images.`
        : "Selected model is text-only. Choose a Vision model to analyze images.";
      return;
    }

    const { userContent, systemPrompt, activeTools } = resolvePromptAndSkills(rawContent);
    const request = new AbortController();
    activeRequest = request;
    busy = true;
    error = null;
    followReply = true;

    const wireMessages: ChatRequestMessage[] = [];
    if (systemPrompt) {
      wireMessages.push({ role: "system", content: systemPrompt });
    }
    for (const msg of messages) {
      if (!msg.inHistory) continue;
      wireMessages.push({
        role: msg.role,
        content: msg.content,
        images: msg.images && msg.images.length > 0 ? msg.images : undefined,
      });
    }
    wireMessages.push({
      role: "user",
      content: userContent,
      images: attached.length > 0 ? attached : undefined,
    });

    const turn = messages.length;
    messages.push(
      {
        role: "user",
        content: rawContent,
        images: attached.length > 0 ? attached : undefined,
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
    const assistant = messages[turn + 1]!;
    draft = "";
    pendingImages = [];

    try {
      const effectiveLocalOnly = consumerMode ? false : localOnly;
      let cancelled = false;

      for (let round = 0; round < MAX_TOOL_ROUNDS; round++) {
        let roundText = "";
        const reply = await streamChatMessage(
          selectedModel,
          wireMessages,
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
            if (chunk.evidence) assistant.evidence = chunk.evidence;
          },
          activeTools,
        );
        if (destroyed) return;

        assistant.evidence = reply.evidence;
        if (reply.cancelled) {
          cancelled = true;
          break;
        }

        const isSharded =
          reply.evidence?.routed_via === "trusted-circle-sharded" ||
          reply.evidence?.trust_label === "trusted-circle-sharded";
        if (isSharded) {
          await refreshTelemetry();
          if (!destroyed) {
            assistant.shardSummary = buildShardSummary(telemetry);
          }
        }

        // If no verified tool calls were requested, we're done!
        if (!reply.tool_calls || reply.tool_calls.length === 0) {
          break;
        }

        // Record the assistant's tool-call turn on the wire history.
        wireMessages.push({
          role: "assistant",
          content: roundText,
          tool_calls: reply.tool_calls,
        });

        for (const call of reply.tool_calls) {
          if (destroyed || request.signal.aborted) {
            cancelled = true;
            break;
          }
          const spec = toolsHub?.active_tool_definitions.find((t) => t.name === call.function.name);
          const displayName = spec?.display_name ?? call.function.name;
          const source = spec?.source ?? "Tool";

          const activity: ToolCallActivity = {
            id: call.id,
            name: displayName,
            arguments: call.function.arguments,
            source,
            status: "pending",
          };
          assistant.toolActivities = [...(assistant.toolActivities ?? []), activity];

          const autoApproved =
            Boolean(spec?.safe_auto_approve) || sessionApprovedTools.has(call.function.name);

          let allowed = autoApproved;
          if (!autoApproved) {
            const decision = await requestToolApproval(call, displayName, source);
            if (decision === "session") {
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
            break;
          }

          let toolResultText = "";
          if (!allowed) {
            activity.status = "denied";
            activity.output = "Denied by user.";
            toolResultText = "User denied permission to run this tool.";
          } else {
            activity.status = "running";
            assistant.toolActivities = [...(assistant.toolActivities ?? [])];
            const execResult = await toolsHubApi.executeTool(
              call.function.name,
              call.function.arguments ?? {},
            );
            activity.status = execResult.ok ? "done" : "error";
            activity.source = execResult.source;
            activity.output = execResult.output;
            toolResultText = execResult.ok
              ? execResult.output
              : `Tool error: ${execResult.output}`;
          }
          assistant.toolActivities = [...(assistant.toolActivities ?? [])];

          wireMessages.push({
            role: "tool",
            tool_call_id: call.id,
            content: toolResultText,
          });
        }

        if (cancelled) break;
        if (assistant.content && !assistant.content.endsWith("\n\n")) {
          assistant.content += "\n\n";
        }
      }

      assistant.status = cancelled ? "stopped" : "complete";
      if (!cancelled) {
        messages[turn]!.inHistory = true;
        assistant.inHistory = true;
        await persistCurrentThread();
      }
    } catch (cause) {
      if (destroyed) return;
      assistant.status = "interrupted";
      assistant.evidence = null;
      error = cause instanceof Error ? cause.message : String(cause);
    } finally {
      pendingApproval = null;
      activeRequest = undefined;
      if (!destroyed) {
        busy = false;
        stopping = false;
      }
    }
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      void send();
    }
  }

  async function copyTranscript() {
    const lines = [
      `# LUCID Chat Transcript (${selectedModel || "unknown"})`,
      "",
      ...messages.flatMap((m) => {
        const meta: string[] = [];
        if (m.evidence?.routed_via) meta.push(`Route: ${m.evidence.routed_via}`);
        if (m.evidence?.trust_label) meta.push(`Trust: ${m.evidence.trust_label}`);
        const header =
          m.role === "user"
            ? "## You"
            : `## Assistant${meta.length > 0 ? ` (${meta.join(" · ")})` : ""}`;
        return [header, "", m.content || "_(no text)_", ""];
      }),
    ];
    await onCopy(lines.join("\n"), "chat transcript");
  }
</script>

<section class="chat-shell" class:bare={bare}>
  {#if historyOpen}
    <aside class="history-sidebar" aria-label="Chats and folders">
      <div class="history-top">
        <div class="history-title-row">
          <strong class="sidebar-heading">Chats</strong>
          <div class="history-top-actions">
            <button
              class="primary small new-chat-btn"
              onclick={startNewChat}
              disabled={busy}
              title="Start a new conversation"
            >
              <svg class="btn-ico" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
                <path d="M10 4v12M4 10h12" />
              </svg>
              New Chat
            </button>
          </div>
        </div>

        {#if effectiveTorLocked}
          <div class="history-tor-note">
            Tor / TailsOS mode: chats stay strictly in RAM and are never written to disk.
          </div>
        {:else}
          <input
            type="search"
            class="history-search"
            placeholder="Search chats & folders…"
            value={searchQuery}
            oninput={(e) => handleSearchInput(e.currentTarget.value)}
          />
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
              + Folder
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
                      onclick={() => {
                        renamingFolder = folder;
                        renameFolderDraft = folder;
                      }}
                    >
                      Edit
                    </button>
                    <button
                      type="button"
                      class="icon-btn danger"
                      title="Delete folder (keeps chats)"
                      onclick={() => void removeFolder(folder)}
                    >
                      ×
                    </button>
                  </div>
                {/if}
              </div>
            {/each}
          </div>
        </div>
      {/if}

      <div class="history-list">
        {#each filteredThreads as thread (thread.id)}
          <div
            class="thread-item"
            class:active={thread.id === currentThreadId}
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
              <button class="thread-main" onclick={() => openThread(thread.id)} disabled={busy}>
                <span class="thread-title-line">
                  {#if thread.pinned}
                    <span class="pin-dot" title="Pinned"></span>
                  {/if}
                  <span class="thread-title truncate">{thread.title}</span>
                </span>
                <span class="thread-meta">
                  <span>{formatRelativeTime(thread.updated_at_ms)}</span>
                  {#if thread.folder && selectedFolder === "__all__"}
                    <span>·</span>
                    <span class="thread-folder-tag truncate">{thread.folder}</span>
                  {:else}
                    <span>·</span>
                    <span>{thread.message_count} msgs</span>
                  {/if}
                </span>
                {#if thread.match_snippet}
                  <span class="thread-snippet">{thread.match_snippet}</span>
                {:else if thread.preview}
                  <span class="thread-preview truncate">{thread.preview}</span>
                {/if}
              </button>
              <div class="thread-actions">
                <button
                  type="button"
                  class="icon-btn"
                  class:pinned={thread.pinned}
                  title={thread.pinned ? "Unpin chat" : "Pin chat"}
                  onclick={() => void togglePinThread(thread)}
                >
                  {thread.pinned ? "Unpin" : "Pin"}
                </button>
                {#if folders.length > 0}
                  <button
                    type="button"
                    class="icon-btn"
                    title="Move to folder"
                    onclick={() =>
                      (movingThreadId = movingThreadId === thread.id ? null : thread.id)}
                  >
                    Move
                  </button>
                {/if}
                <button
                  type="button"
                  class="icon-btn"
                  title="Rename chat"
                  onclick={() => {
                    renamingThreadId = thread.id;
                    renameDraft = thread.title;
                  }}
                >
                  Edit
                </button>
                <button
                  type="button"
                  class="icon-btn danger"
                  title="Delete chat"
                  onclick={() => removeThread(thread.id)}
                >
                  ×
                </button>
              </div>
              {#if movingThreadId === thread.id}
                <div class="move-picker">
                  <select
                    aria-label="Select folder"
                    value={thread.folder ?? ""}
                    onchange={(e) =>
                      void moveThreadToFolder(thread.id, e.currentTarget.value || null)}
                  >
                    <option value="">Unfiled</option>
                    {#each folders as f (f)}
                      <option value={f}>{f}</option>
                    {/each}
                  </select>
                </div>
              {/if}
            {/if}
          </div>
        {:else}
          <div class="history-empty">
            {#if effectiveTorLocked}
              RAM-only session active.
            {:else if searchQuery.trim()}
              No saved chats match "{searchQuery.trim()}".
            {:else if selectedFolder !== "__all__" && selectedFolder !== "__unfiled__"}
              No chats in <strong>{selectedFolder}</strong> yet. Drag any chat here or start a new one.
            {:else if historyConfig.enabled}
              Your saved conversations will appear here automatically.
            {:else}
              Turn on <strong>Save chats locally</strong> below to keep searchable history &amp; folders on this device.
            {/if}
          </div>
        {/each}
      </div>

      {#if !effectiveTorLocked}
        <div class="history-footer">
          <label class="save-toggle">
            <input
              type="checkbox"
              checked={historyConfig.enabled}
              onchange={(e) => toggleSaveHistory(e.currentTarget.checked)}
            />
            <span>Save chats locally</span>
          </label>
          {#if threads.length > 0}
            <button class="ghost small danger-text" onclick={wipeAllHistory} disabled={busy}>
              Clear All
            </button>
          {/if}
        </div>
      {/if}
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
          <strong>Drop screenshot or image to analyze</strong>
          <span>
            {#if selectedSupportsVision}
              PNG, JPEG, WebP, or GIF · auto-sized for {selectedModel}
            {:else if firstVisionModel}
              PNG, JPEG, WebP, or GIF · you can switch to {firstVisionModel} with one click
            {:else}
              PNG, JPEG, WebP, or GIF · requires a Vision model with an mmproj projector
            {/if}
          </span>
        </div>
      </div>
    {/if}

    <div class="chat-controls">
      <button
        type="button"
        class="ghost small sidebar-toggle-btn"
        class:active-pill={historyOpen}
        onclick={() => {
          historyOpen = !historyOpen;
          if (historyOpen) void refreshHistory();
        }}
        title={historyOpen ? "Hide chats sidebar" : "Show chats & folders sidebar"}
        aria-label={historyOpen ? "Hide sidebar" : "Show sidebar"}
      >
        <svg class="badge-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <rect x="3" y="4" width="18" height="16" rx="2" />
          <path d="M9 4v16" />
        </svg>
      </button>

      <label class="model-picker">
        <select bind:value={selectedModel} disabled={busy || models.length === 0} aria-label="Model">
          {#if models.length === 0}
            <option value="">No models available</option>
          {:else}
            {#each models as model}
              <option value={model}>{model}{visionSet.has(model) ? " · Vision" : ""}</option>
            {/each}
          {/if}
        </select>
      </label>

      {#if selectedSupportsVision}
        <span class="badge vision" title="Multimodal Vision enabled: drop, paste, or pick PNG, JPEG, WebP, or GIF images">
          <svg class="badge-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <rect x="3" y="3" width="18" height="18" rx="3" />
            <circle cx="8.5" cy="8.5" r="1.5" />
            <path d="m21 15-5-5L5 21" />
          </svg>
          Vision
        </span>
      {/if}

      <button
        class="ghost small"
        class:active-pill={activeToolCount > 0 || enabledSkills.length > 0}
        onclick={() => {
          void refreshToolsHub();
          showToolsModal = true;
        }}
        title="Manage built-in tools, skills, and MCP servers"
      >
        Tools &amp; Skills{#if activeToolCount > 0} ({activeToolCount}){/if}
      </button>

      {#if !consumerMode}
        <label class="toggle">
          <input type="checkbox" bind:checked={localOnly} disabled={busy} />
          <span>Local Only</span>
        </label>
      {/if}

      {#if activeShardBanner}
        <span class="badge sharded" title="Distributed across your trusted circle over Noise /phase/shard-rpc">
          <svg class="badge-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <path d="m3.75 13.5 10.5-11.25L12 10.5h8.25L9.75 21.75 12 13.5H3.75Z" />
          </svg>
          {activeShardBanner}
        </span>
      {/if}

      <div class="chat-header-actions toolbar-right">
        {#if currentThreadFolder}
          <span class="folder-pill" title={`Filed in folder "${currentThreadFolder}"`}>
            {currentThreadFolder}
          </span>
        {/if}
        <button class="ghost small" onclick={copyTranscript} disabled={busy || messages.length === 0}>
          Copy
        </button>
        {#if !historyOpen}
          <button class="ghost small" onclick={startNewChat} disabled={busy || messages.length === 0}>
            New Chat
          </button>
        {/if}
        {#if onClose}
          <button class="ghost chat-close-btn" onclick={onClose} aria-label="Close">
            <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="M5 5l10 10M15 5 5 15" />
            </svg>
          </button>
        {/if}
      </div>
    </div>

    {#if enabledSkills.length > 0}
      <div class="active-skills-bar">
        <span class="skills-label">Active skills:</span>
        {#each enabledSkills as skill (skill.id)}
          <span class="skill-chip">/{skill.trigger} · {skill.name}</span>
        {/each}
      </div>
    {/if}

    {#if error}
      <div class="error-banner" role="alert">{error}</div>
    {/if}

    <div class="messages" bind:this={messageList} onscroll={trackScroll}>
      <div class="messages-inner">
      {#if messages.length === 0}
        <div class="empty-state">
          <h2 class="welcome-title">
            {#if effectiveTorLocked}
              Private Tor Session
            {:else if localOnly}
              Local-Only Session
            {:else}
              What would you like to work on?
            {/if}
          </h2>
          <p class="welcome-sub">
            {#if selectedSupportsVision}
              Using <strong>{selectedModel}</strong> (Vision). Drop or paste a screenshot, or start typing below.
            {:else if selectedModel}
              Using <strong>{selectedModel}</strong>.
              {#if effectiveTorLocked}
                Routed over Tor and kept strictly in RAM.
              {:else if historyConfig.enabled}
                Conversations save privately to this device and can be organized in folders.
              {:else}
                Ephemeral session — enable Save chats locally in the sidebar to keep searchable history &amp; folders.
              {/if}
            {:else}
              Select a model above to start chatting.
            {/if}
          </p>
          {#if selectedModel}
            <div class="starter-prompts">
              <button
                type="button"
                class="starter-chip"
                onclick={() => (draft = "/diagram ")}
              >
                <strong>/diagram</strong>
                <span>Architecture or Mermaid flowchart</span>
              </button>
              <button
                type="button"
                class="starter-chip"
                onclick={() => (draft = "/research ")}
              >
                <strong>/research</strong>
                <span>Deep structured analysis</span>
              </button>
              <button
                type="button"
                class="starter-chip"
                onclick={() => (draft = "/concise ")}
              >
                <strong>/concise</strong>
                <span>Direct answer, zero fluff</span>
              </button>
              {#if selectedSupportsVision}
                <button
                  type="button"
                  class="starter-chip vision-chip"
                  onclick={() => imageInputEl?.click()}
                >
                  <strong>Analyze Image</strong>
                  <span>Drop, paste, or pick a screenshot</span>
                </button>
              {/if}
            </div>
          {/if}
        </div>
      {:else}
        {#each messages as message}
          <article class:user={message.role === "user"} class="message">
            <div class="message-header">
              <span class="message-role">{message.role === "user" ? "You" : "Assistant"}</span>
              {#if message.role === "assistant" && message.content}
                <button class="ghost copy" onclick={() => onCopy(message.content, "reply")} aria-label="Copy assistant reply">
                  Copy
                </button>
              {/if}
            </div>

            {#if message.toolActivities && message.toolActivities.length > 0}
              <div class="tool-activity-list">
                {#each message.toolActivities as act (act.id)}
                  <details class="tool-activity" open={act.status === "running"}>
                    <summary class="tool-activity-head">
                      <span class="tool-dot" class:ok={act.status === "done"} class:err={act.status === "error" || act.status === "denied"} class:run={act.status === "running"}></span>
                      <strong>{act.name}</strong>
                      <span class="tool-src">{act.source}</span>
                      <span class="tool-status">{act.status}</span>
                    </summary>
                    <div class="tool-activity-body">
                      <div class="tool-section-label">Arguments</div>
                      <pre class="tool-pre">{JSON.stringify(act.arguments ?? {}, null, 2)}</pre>
                      {#if act.output}
                        <div class="tool-section-label">Result</div>
                        <pre class="tool-pre">{act.output}</pre>
                      {/if}
                    </div>
                  </details>
                {/each}
              </div>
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
            {#if message.status === "streaming" && !message.content}
              <div class="reply-status" role="status">{message.statusMessage || "Waiting for the model…"}</div>
            {:else if message.status === "stopped"}
              <div class="reply-status" role="status">Reply stopped</div>
            {:else if message.status === "interrupted"}
              <div class="reply-status">Reply interrupted</div>
            {/if}
            {#if message.role === "assistant" && message.evidence}
              <div class="evidence" aria-label="Response provenance">
                {#if message.shardSummary}
                  <span class="badge sharded">
                    <svg class="badge-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                      <path d="m3.75 13.5 10.5-11.25L12 10.5h8.25L9.75 21.75 12 13.5H3.75Z" />
                    </svg>
                    {message.shardSummary}
                  </span>
                {:else if message.evidence.routed_via}
                  <span class="badge">Route: {message.evidence.routed_via}</span>
                {/if}
                {#if message.evidence.trust_label}
                  <span class="badge">Trust: {message.evidence.trust_label}</span>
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
              </div>
            {/if}
          </article>
        {/each}
      {/if}

      {#if pendingApproval}
        <div class="approval-card" role="alertdialog" aria-label="Approve tool execution">
          <div class="approval-head">
            <div>
              <strong>Allow tool: {pendingApproval.displayName}?</strong>
              <span class="tool-src">{pendingApproval.source} · Receipt verified</span>
            </div>
          </div>
          <pre class="tool-pre">{JSON.stringify(pendingApproval.call.function.arguments ?? {}, null, 2)}</pre>
          <div class="approval-actions">
            <button class="primary small" onclick={() => pendingApproval?.resolve("once")}>
              Allow Once
            </button>
            <button class="ghost small" onclick={() => pendingApproval?.resolve("session")}>
              Allow for This Chat
            </button>
            <button class="ghost small danger-text" onclick={() => pendingApproval?.resolve("deny")}>
              Deny
            </button>
          </div>
        </div>
      {/if}
      </div>
    </div>

    <div class="composer-shell">
    {#if pendingImages.length > 0 && !selectedSupportsVision}
      <div class="vision-switch-banner" role="status">
        <span>
          {#if firstVisionModel}
            <strong>{selectedModel || "Current model"}</strong> is text-only. Switch to a Vision model to analyze attached images.
          {:else}
            <strong>{selectedModel || "Current model"}</strong> is text-only, and no Vision model is currently available.
          {/if}
        </span>
        {#if firstVisionModel}
          <button
            class="primary small"
            onclick={() => {
              selectedModel = firstVisionModel;
              error = null;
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
              title={`${img.name} (${img.width}×${img.height}, ~${img.kb} KB)`}
            >
              <img src={img.dataUrl} alt={img.name} />
            </button>
            <div class="pending-thumb-meta">
              <span class="truncate">{img.name}</span>
              <span class="pending-thumb-size">{img.width}×{img.height} · ~{img.kb} KB</span>
            </div>
            <button
              type="button"
              class="pending-remove"
              onclick={() => removePendingImage(img.id)}
              aria-label={`Remove ${img.name}`}
              disabled={busy}
            >
              ×
            </button>
          </div>
        {/each}
      </div>
    {/if}

    <div class="composer">
      <input
        bind:this={imageInputEl}
        type="file"
        accept="image/png,image/jpeg,image/webp,image/gif"
        multiple
        class="hidden-file-input"
        onchange={handleFileInputChange}
      />
      <button
        type="button"
        class="ghost attach-btn"
        onclick={() => imageInputEl?.click()}
        disabled={busy || !selectedModel || pendingImages.length >= MAX_PENDING_IMAGES}
        title={selectedSupportsVision
          ? "Attach PNG, JPEG, WebP, or GIF image (or drag-and-drop / paste a screenshot)"
          : "Attach image (requires a Vision model)"}
        aria-label="Attach image"
      >
        <svg class="attach-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <rect x="3" y="3" width="18" height="18" rx="3" />
          <circle cx="8.5" cy="8.5" r="1.5" />
          <path d="m21 15-5-5L5 21" />
        </svg>
        <span>Image</span>
      </button>
      <textarea
        aria-label="Message"
        rows="3"
        placeholder={selectedSupportsVision
          ? "Message the selected Vision model… Drop or paste a screenshot (PNG, JPEG, WebP, GIF)"
          : "Message the selected model… (or start with /diagram, /research, /concise)"}
        bind:value={draft}
        onkeydown={handleKeydown}
        onpaste={handlePaste}
        disabled={busy || !selectedModel}
      ></textarea>
      {#if busy}
        <button class="primary" onclick={stop} disabled={stopping}>
          {stopping ? "Stopping…" : "Stop"}
        </button>
      {:else}
        <button
          class="primary"
          onclick={send}
          disabled={(!draft.trim() && pendingImages.length === 0) ||
            !selectedModel ||
            (pendingImages.length > 0 && !selectedSupportsVision)}
        >
          Send
        </button>
      {/if}
    </div>
    </div>
  </div>
</section>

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
    onUpdate={(next) => (toolsHub = next)}
    onClose={() => (showToolsModal = false)}
  />
{/if}

<style>
  .chat-shell {
    display: flex;
    flex: 1;
    min-height: 0;
    overflow: hidden;
    background: var(--bg-elevated);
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

  .history-sidebar {
    width: 274px;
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

  .history-top-actions {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .new-chat-btn {
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }

  .btn-ico {
    width: 12px;
    height: 12px;
    flex-shrink: 0;
  }

  .folders-section {
    padding: 8px 10px;
    border-bottom: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    gap: 6px;
    max-height: 220px;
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
    font-weight: 700;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-secondary);
  }

  .folder-add-btn {
    border: 0;
    background: transparent;
    color: var(--accent);
    font-size: 11.5px;
    font-weight: 600;
    padding: 1px 5px;
    border-radius: 5px;
    cursor: pointer;
  }

  .folder-add-btn:hover {
    background: var(--bg-hover);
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
  }

  .folder-list {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .folder-row-wrap {
    display: flex;
    align-items: center;
    gap: 2px;
    border-radius: 7px;
    border: 1px solid transparent;
    transition: background 0.12s ease, border-color 0.12s ease;
  }

  .folder-row-wrap.drop-target {
    background: rgba(0, 113, 227, 0.14);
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
    cursor: pointer;
  }

  .folder-row:hover {
    background: var(--bg-hover);
    color: var(--text);
  }

  .folder-row.active {
    background: var(--bg-elevated);
    color: var(--text);
    font-weight: 600;
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.08);
  }

  .folder-ico {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
    opacity: 0.78;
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

  .save-toggle {
    display: flex;
    align-items: center;
    gap: 7px;
    font-size: 12px;
    color: var(--text-secondary);
    cursor: pointer;
  }

  .save-toggle input {
    width: auto;
  }

  .history-search {
    width: 100%;
    padding: 6px 10px;
    font-size: 12.5px;
    border-radius: 8px;
  }

  .history-tor-note {
    padding: 7px 9px;
    border-radius: 8px;
    font-size: 11.5px;
    background: var(--pop-tor-bg);
    border: 1px solid var(--pop-tor-border);
    color: var(--pop-tor-text);
  }

  .history-list {
    flex: 1;
    overflow-y: auto;
    padding: 8px;
    display: flex;
    flex-direction: column;
    gap: 3px;
  }

  .thread-item {
    display: flex;
    flex-wrap: wrap;
    align-items: flex-start;
    gap: 4px;
    padding: 8px 9px;
    border-radius: 9px;
    border: 1px solid transparent;
    background: transparent;
    transition: background 0.12s ease, border-color 0.12s ease;
  }

  .thread-item.dragging-thread {
    opacity: 0.55;
  }

  .thread-item:hover {
    background: var(--bg-hover);
  }

  .thread-item.active {
    background: var(--bg-elevated);
    border-color: var(--border);
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.07);
  }

  .thread-main {
    flex: 1;
    min-width: 0;
    text-align: left;
    border: 0;
    background: transparent;
    padding: 0;
    color: inherit;
    display: flex;
    flex-direction: column;
    gap: 2px;
    cursor: pointer;
  }

  .thread-title-line {
    display: flex;
    align-items: center;
    gap: 5px;
    min-width: 0;
  }

  .pin-dot {
    width: 6px;
    height: 6px;
    border-radius: 999px;
    background: var(--accent);
    flex-shrink: 0;
  }

  .thread-title {
    font-size: 13px;
    font-weight: 560;
    letter-spacing: -0.008em;
    color: var(--text);
  }

  .thread-meta {
    display: flex;
    align-items: center;
    gap: 4px;
    font-size: 11px;
    color: var(--text-secondary);
    min-width: 0;
  }

  .thread-folder-tag {
    color: var(--accent);
    font-weight: 550;
  }

  .thread-preview,
  .thread-snippet {
    font-size: 11.5px;
    line-height: 1.4;
    color: var(--text-secondary);
  }

  .thread-snippet {
    color: var(--accent);
    overflow-wrap: anywhere;
  }

  .thread-actions {
    display: flex;
    gap: 2px;
    opacity: 0;
    transition: opacity 0.12s ease;
  }

  .thread-item:hover .thread-actions,
  .thread-item.active .thread-actions {
    opacity: 1;
  }

  .icon-btn {
    border: 0;
    background: transparent;
    color: var(--text-secondary);
    font-size: 10.5px;
    padding: 2px 4px;
    border-radius: 5px;
    cursor: pointer;
  }

  .icon-btn.pinned {
    color: var(--accent);
    font-weight: 600;
  }

  .move-picker {
    width: 100%;
    padding-top: 5px;
  }

  .move-picker select {
    width: 100%;
    min-width: 0;
    max-width: none;
    font-size: 11.5px;
    padding: 3px 6px;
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
    padding: 4px 6px;
    font-size: 12.5px;
  }

  .history-empty {
    padding: 20px 12px;
    font-size: 12px;
    color: var(--text-secondary);
    text-align: center;
    line-height: 1.5;
  }

  .history-footer {
    padding: 10px 12px;
    border-top: 1px solid var(--border);
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }

  .chat-panel {
    display: flex;
    min-height: 0;
    min-width: 0;
    flex: 1;
    flex-direction: column;
    overflow: hidden;
    background: var(--bg);
  }

  .chat-controls {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 10px 18px;
    flex-wrap: wrap;
    border-bottom: 1px solid var(--border);
    background: var(--bg-elevated);
  }

  .sidebar-toggle-btn {
    padding: 5px 7px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
  }

  .model-picker {
    display: flex;
    align-items: center;
  }

  .toolbar-right {
    margin-left: auto;
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .folder-pill {
    font-size: 11.5px;
    font-weight: 600;
    padding: 2px 9px;
    border-radius: 999px;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
    color: var(--text-secondary);
  }

  .chat-controls label {
    display: flex;
    align-items: center;
    gap: 7px;
    font-size: 12.5px;
  }

  .active-pill {
    background: var(--bg-subtle);
    border-color: var(--accent);
    color: var(--text);
  }

  .active-skills-bar {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 6px;
    padding: 6px 18px;
    border-bottom: 1px solid var(--border);
    background: var(--bg-subtle);
    font-size: 11.5px;
  }

  .skills-label {
    color: var(--text-secondary);
  }

  .skill-chip {
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    font-weight: 600;
  }

  select {
    min-width: 200px;
    max-width: min(360px, 46vw);
    font-size: 13px;
    font-weight: 550;
  }

  .toggle {
    color: var(--text-secondary);
  }

  .toggle input {
    width: auto;
  }

  .error-banner {
    padding: 10px 18px;
    color: var(--red);
    background: rgba(220, 38, 38, 0.12);
    border-bottom: 1px solid rgba(220, 38, 38, 0.25);
    font-size: 13px;
  }

  .messages {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 28px clamp(16px, 4vw, 40px) 24px;
  }

  .messages-inner {
    max-width: 780px;
    width: 100%;
    min-height: 100%;
    margin: 0 auto;
    display: flex;
    flex-direction: column;
    gap: 24px;
  }

  .empty-state {
    display: flex;
    flex: 1;
    min-height: 260px;
    align-items: center;
    justify-content: center;
    flex-direction: column;
    gap: 10px;
    color: var(--text-secondary);
    text-align: center;
    padding: 12px 16px 36px;
  }

  .welcome-title {
    margin: 0;
    font-size: 26px;
    font-weight: 650;
    letter-spacing: -0.03em;
    line-height: 1.2;
    color: var(--text);
  }

  .welcome-sub {
    margin: 0;
    max-width: 520px;
    font-size: 14.5px;
    line-height: 1.6;
    color: var(--text-secondary);
  }

  .welcome-sub strong {
    color: var(--text);
    font-weight: 600;
  }

  .starter-prompts {
    display: flex;
    flex-wrap: wrap;
    justify-content: center;
    gap: 8px;
    margin-top: 12px;
    max-width: 660px;
  }

  .starter-chip {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 2px;
    padding: 10px 14px;
    border-radius: 12px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    text-align: left;
    cursor: pointer;
    transition: border-color 0.14s ease, transform 0.14s ease, background 0.14s ease;
  }

  .starter-chip:hover {
    border-color: var(--accent);
    background: var(--bg-hover);
    transform: translateY(-1px);
  }

  .starter-chip strong {
    font-size: 12.5px;
    font-weight: 650;
    color: var(--text);
  }

  .starter-chip span {
    font-size: 11.5px;
    color: var(--text-secondary);
  }

  .starter-chip.vision-chip {
    border-color: rgba(139, 92, 246, 0.35);
  }

  .starter-chip.vision-chip strong {
    color: #8b5cf6;
  }

  .message {
    width: 100%;
    padding: 4px 2px;
    border: none;
    border-radius: 0;
    background: transparent;
  }

  .message.user {
    width: fit-content;
    max-width: min(82%, 620px);
    align-self: flex-end;
    padding: 12px 16px;
    border: 1px solid var(--border);
    border-radius: 16px;
    background: var(--bg-elevated);
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.06);
  }

  .message-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin-bottom: 6px;
  }

  .message .copy {
    opacity: 0;
    transition: opacity 0.14s ease;
  }

  .message:hover .copy {
    opacity: 1;
  }

  .copy,
  .small {
    padding: 4px 9px;
    font-size: 11.5px;
  }

  .reply-status {
    color: var(--text-secondary);
    font-size: 12.5px;
    margin-top: 4px;
  }

  .message-role {
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.055em;
    text-transform: uppercase;
    color: var(--text-secondary);
  }

  .message-content {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font-size: 15px;
    line-height: 1.65;
    letter-spacing: -0.005em;
    -webkit-font-smoothing: antialiased;
  }

  .tool-activity-list {
    display: flex;
    flex-direction: column;
    gap: 6px;
    margin-bottom: 8px;
  }

  .tool-activity {
    border: 1px solid var(--border);
    border-radius: 9px;
    background: var(--bg-elevated);
    overflow: hidden;
  }

  .tool-activity-head {
    display: flex;
    align-items: center;
    gap: 7px;
    padding: 6px 10px;
    font-size: 12px;
    cursor: pointer;
    user-select: none;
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
  }

  .tool-src {
    font-size: 11px;
    color: var(--text-secondary);
  }

  .tool-status {
    margin-left: auto;
    font-size: 11px;
    text-transform: uppercase;
    color: var(--text-secondary);
  }

  .tool-activity-body {
    padding: 8px 10px;
    border-top: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .tool-section-label {
    font-size: 10.5px;
    font-weight: 700;
    text-transform: uppercase;
    color: var(--text-secondary);
  }

  .tool-pre {
    margin: 0;
    padding: 8px 10px;
    border-radius: 7px;
    background: var(--bg-subtle);
    font-size: 11.5px;
    max-height: 180px;
    overflow: auto;
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
  }

  .approval-card {
    align-self: flex-start;
    width: min(560px, 100%);
    padding: 12px 14px;
    border-radius: 12px;
    border: 1px solid var(--accent);
    background: var(--bg-elevated);
    display: flex;
    flex-direction: column;
    gap: 8px;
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

  .approval-actions {
    display: flex;
    gap: 8px;
    flex-wrap: wrap;
  }

  .evidence {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: 9px;
  }

  .badge {
    padding: 3px 8px;
    border-radius: 999px;
    background: var(--bg-elevated);
    color: var(--text-secondary);
    font-size: 11px;
    font-weight: 600;
  }

  .badge.verified {
    color: var(--green);
    background: rgba(40, 167, 69, 0.16);
  }

  .chat-header-actions {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
  }

  .chat-close-btn {
    width: 28px;
    height: 28px;
    padding: 0;
    border-radius: 999px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    color: var(--text-secondary);
  }

  .chat-close-btn:hover {
    color: var(--text);
  }

  .chat-close-btn svg {
    width: 15px;
    height: 15px;
    display: block;
  }

  .badge.sharded {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    color: var(--hud-tx-text);
    background: rgba(14, 165, 233, 0.14);
    border: 1px solid rgba(14, 165, 233, 0.32);
  }

  .badge.vision {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    color: #8b5cf6;
    background: rgba(124, 58, 237, 0.14);
    border: 1px solid rgba(124, 58, 237, 0.32);
  }

  .chat-panel {
    position: relative;
  }

  .chat-panel.dragging {
    outline: 2px dashed rgba(124, 58, 237, 0.7);
    outline-offset: -4px;
  }

  .drop-overlay {
    position: absolute;
    inset: 0;
    z-index: 25;
    display: flex;
    align-items: center;
    justify-content: center;
    background: rgba(15, 23, 42, 0.62);
    backdrop-filter: blur(4px);
    pointer-events: none;
  }

  .drop-card {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 8px;
    padding: 24px 32px;
    border-radius: 14px;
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

  .vision-switch-banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 8px 14px;
    border-top: 1px solid var(--border);
    background: rgba(124, 58, 237, 0.1);
    font-size: 12.5px;
    color: var(--text);
  }

  .pending-images {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    padding: 10px 14px 4px;
    border-top: 1px solid var(--border);
    background: var(--bg-subtle);
  }

  .pending-thumb {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 5px 8px 5px 5px;
    border-radius: 10px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    max-width: 220px;
  }

  .pending-thumb-preview {
    padding: 0;
    border: none;
    background: transparent;
    cursor: pointer;
    flex-shrink: 0;
  }

  .pending-thumb-preview img {
    width: 44px;
    height: 44px;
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
    background: transparent;
    border: none;
    color: var(--text-secondary);
    font-size: 15px;
    line-height: 1;
    padding: 2px 4px;
    cursor: pointer;
    flex-shrink: 0;
  }

  .pending-remove:hover {
    color: var(--red, #dc2626);
  }

  .message-images {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin: 6px 0 8px;
  }

  .message-image-btn {
    padding: 0;
    border: 1px solid var(--border);
    border-radius: 8px;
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

  .hidden-file-input {
    display: none;
  }

  .attach-btn {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    white-space: nowrap;
    align-self: flex-end;
  }

  .attach-ico {
    width: 15px;
    height: 15px;
    flex-shrink: 0;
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

  .badge-ico {
    width: 12px;
    height: 12px;
    flex-shrink: 0;
  }

  .badge.unverified {
    color: var(--amber);
    background: rgba(217, 119, 6, 0.16);
  }

  .composer-shell {
    width: 100%;
    max-width: 816px;
    margin: 0 auto;
    padding: 0 clamp(12px, 3vw, 24px) 16px;
  }

  .composer {
    display: flex;
    align-items: flex-end;
    gap: 10px;
    padding: 10px 12px;
    border: 1px solid var(--border);
    border-radius: 16px;
    background: var(--bg-elevated);
    box-shadow: 0 4px 20px rgba(0, 0, 0, 0.1);
    transition: border-color 0.14s ease, box-shadow 0.14s ease;
  }

  .composer:focus-within {
    border-color: var(--accent);
    box-shadow: 0 6px 24px rgba(0, 113, 227, 0.14);
  }

  .composer-shell .vision-switch-banner {
    border: 1px solid rgba(124, 58, 237, 0.3);
    border-radius: 12px;
    margin-bottom: 8px;
  }

  .composer-shell .pending-images {
    border: 1px solid var(--border);
    border-radius: 12px;
    margin-bottom: 8px;
    padding: 8px 10px;
  }

  textarea {
    flex: 1;
    min-height: 54px;
    max-height: 220px;
    resize: vertical;
    border: none;
    background: transparent;
    padding: 4px 2px;
    font-size: 14.5px;
    line-height: 1.55;
    box-shadow: none;
  }

  textarea:focus {
    outline: none;
    box-shadow: none;
  }

  .truncate {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  @media (max-width: 640px) {
    .history-sidebar {
      width: 200px;
    }

    .chat-controls label,
    select {
      width: 100%;
      max-width: none;
    }

    .toggle {
      margin-left: 0;
    }

    .composer {
      align-items: stretch;
      flex-direction: column;
    }
  }
</style>
