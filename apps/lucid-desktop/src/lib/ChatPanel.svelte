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
    initialModel?: string | null;
    onCopy: (text: string, label: string) => Promise<void>;
    onClose?: () => void;
    bare?: boolean;
    consumerMode?: boolean;
    torActive?: boolean;
  }

  let {
    models,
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

  // Opt-in local searchable history state
  let historyOpen = $state(false);
  let historyConfig = $state<ChatHistoryConfig>({
    enabled: false,
    tor_locked: false,
    thread_count: 0,
  });
  let threads = $state<ChatThreadSummary[]>([]);
  let searchQuery = $state("");
  let searchTimer: ReturnType<typeof setTimeout> | null = null;
  let currentThreadId = $state<string>(newUuid());
  let currentThreadTitle = $state<string>("");
  let currentThreadCreatedAt = $state<number>(0);
  let renamingThreadId = $state<string | null>(null);
  let renameDraft = $state<string>("");

  // GUI Tools, Skills & MCP Hub state
  let toolsHub = $state<ToolsHubSnapshot | null>(null);
  let showToolsModal = $state(false);
  let pendingApproval = $state<PendingApproval | null>(null);
  let sessionApprovedTools = $state<Set<string>>(new Set());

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
        threads = await chatHistoryApi.listThreads(searchQuery);
      } else {
        threads = [];
      }
    } catch {
      // History is optional; never block chat.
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
      initializedModel = true;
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
        created_at_ms: currentThreadCreatedAt,
        updated_at_ms: Date.now(),
        messages: storedMessages,
      });
      if (!destroyed) {
        currentThreadTitle = saved.title;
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
      currentThreadCreatedAt = loaded.created_at_ms;
      if (loaded.model && models.includes(loaded.model)) {
        selectedModel = loaded.model;
      }
      messages = loaded.messages.map((m) => ({
        role: (m.role as ChatMessage["role"]) || "assistant",
        content: m.content,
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
      await refreshHistory();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }

  function startNewChat() {
    if (busy) return;
    messages = [];
    error = null;
    currentThreadId = newUuid();
    currentThreadTitle = "";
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
    const rawContent = draft.trim();
    if (!rawContent || !selectedModel || busy) return;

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
      wireMessages.push({ role: msg.role, content: msg.content });
    }
    wireMessages.push({ role: "user", content: userContent });

    const turn = messages.length;
    messages.push(
      { role: "user", content: rawContent, inHistory: false },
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
    <aside class="history-sidebar" aria-label="Local chat history">
      <div class="history-top">
        <div class="history-title-row">
          <strong>History</strong>
          <button class="ghost small" onclick={startNewChat} disabled={busy}>+ New</button>
        </div>

        {#if effectiveTorLocked}
          <div class="history-tor-note">
            Tor / TailsOS mode: chats stay strictly in RAM and are never written to disk.
          </div>
        {:else}
          <label class="save-toggle">
            <input
              type="checkbox"
              checked={historyConfig.enabled}
              onchange={(e) => toggleSaveHistory(e.currentTarget.checked)}
            />
            <span>Save chats locally</span>
          </label>
          <input
            type="search"
            class="history-search"
            placeholder="Search saved chats…"
            value={searchQuery}
            oninput={(e) => handleSearchInput(e.currentTarget.value)}
          />
        {/if}
      </div>

      <div class="history-list">
        {#each threads as thread (thread.id)}
          <div class="thread-item" class:active={thread.id === currentThreadId}>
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
                <span class="thread-title truncate">{thread.title}</span>
                <span class="thread-meta">
                  <span>{formatRelativeTime(thread.updated_at_ms)}</span>
                  <span>·</span>
                  <span>{thread.message_count} msgs</span>
                </span>
                {#if thread.match_snippet}
                  <span class="thread-snippet">{thread.match_snippet}</span>
                {:else if thread.preview}
                  <span class="thread-preview truncate">{thread.preview}</span>
                {/if}
              </button>
              <div class="thread-actions">
                <button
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
                  class="icon-btn danger"
                  title="Delete chat"
                  onclick={() => removeThread(thread.id)}
                >
                  ×
                </button>
              </div>
            {/if}
          </div>
        {:else}
          <div class="history-empty">
            {#if effectiveTorLocked}
              RAM-only session active.
            {:else if searchQuery.trim()}
              No saved chats match "{searchQuery.trim()}".
            {:else if historyConfig.enabled}
              Saved chats will appear here automatically.
            {:else}
              Turn on <strong>Save chats locally</strong> above to keep searchable history on this device.
            {/if}
          </div>
        {/each}
      </div>

      {#if !effectiveTorLocked && threads.length > 0}
        <div class="history-footer">
          <button class="ghost small danger-text" onclick={wipeAllHistory} disabled={busy}>
            Clear All Saved Chats
          </button>
        </div>
      {/if}
    </aside>
  {/if}

  <div class="chat-panel" class:bare={bare} class:consumer={consumerMode} aria-label="LUCID chat">
    {#if !consumerMode}
      <header class="chat-header">
        <div>
          <h2 id="lucid-chat-title">Chat</h2>
          <p class="subtitle">
            {#if effectiveTorLocked}
              Tor mode: RAM-only session, never saved to disk.
            {:else if historyConfig.enabled}
              Saving searchable chat history locally on this device only.
            {:else}
              Ephemeral session (in-memory only). Open History to opt into local saving.
            {/if}
          </p>
        </div>
        <div class="chat-header-actions">
          <button class="ghost" onclick={copyTranscript} disabled={busy || messages.length === 0}>
            Copy Transcript
          </button>
          <button class="ghost" onclick={startNewChat} disabled={busy || messages.length === 0}>
            New Chat
          </button>
          {#if onClose}
            <button class="ghost chat-close-btn" onclick={onClose} aria-label="Close">
              <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="M5 5l10 10M15 5 5 15" />
              </svg>
            </button>
          {/if}
        </div>
      </header>
    {/if}

    <div class="chat-controls">
      <button
        class="ghost small"
        class:active-pill={historyOpen}
        onclick={() => {
          historyOpen = !historyOpen;
          if (historyOpen) void refreshHistory();
        }}
        title="Searchable local chat history"
      >
        History{#if !effectiveTorLocked && historyConfig.thread_count > 0} ({historyConfig.thread_count}){/if}
      </button>

      <label>
        <span>Model</span>
        <select bind:value={selectedModel} disabled={busy || models.length === 0}>
          {#if models.length === 0}
            <option value="">No models available</option>
          {:else}
            {#each models as model}
              <option value={model}>{model}</option>
            {/each}
          {/if}
        </select>
      </label>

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
      {:else}
        <div class="chat-header-actions" style="margin-left: auto;">
          <button class="ghost small" onclick={copyTranscript} disabled={busy || messages.length === 0}>
            Copy
          </button>
          <button class="ghost small" onclick={startNewChat} disabled={busy || messages.length === 0}>
            New Chat
          </button>
        </div>
      {/if}

      {#if activeShardBanner}
        <span class="badge sharded" title="Distributed across your trusted circle over Noise /phase/shard-rpc">
          <svg class="badge-ico" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <path d="m3.75 13.5 10.5-11.25L12 10.5h8.25L9.75 21.75 12 13.5H3.75Z" />
          </svg>
          {activeShardBanner}
        </span>
      {/if}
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
      {#if messages.length === 0}
        <div class="empty-state">
          {#if consumerMode}
            <strong>Ready to chat</strong>
            <span>
              {#if effectiveTorLocked}
                Pick a model above and start chatting. Messages route over Tor and stay in memory only.
              {:else}
                Pick a model above and start chatting with your Trusted Circle.
              {/if}
            </span>
          {:else if localOnly}
            <strong>Local-only chat</strong>
            {#if models.length === 0}
              <span>Add a local model in Models to start a chat.</span>
            {:else}
              <span>Choose a model on this device to keep your prompts here.</span>
            {/if}
          {:else}
            <strong>Start a chat</strong>
            <span>
              {#if historyConfig.enabled && !effectiveTorLocked}
                Conversations are saved locally and searchable in History. Check "Local Only" to keep prompts on this device.
              {:else}
                History stays in memory unless you enable Save in History. Check "Local Only" to keep prompts on this device.
              {/if}
            </span>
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

    <div class="composer">
      <textarea
        aria-label="Message"
        rows="3"
        placeholder="Message the selected model… (or start with /diagram, /research, /concise)"
        bind:value={draft}
        onkeydown={handleKeydown}
        disabled={busy || !selectedModel}
      ></textarea>
      {#if busy}
        <button class="primary" onclick={stop} disabled={stopping}>
          {stopping ? "Stopping…" : "Stop"}
        </button>
      {:else}
        <button class="primary" onclick={send} disabled={!draft.trim() || !selectedModel}>Send</button>
      {/if}
    </div>
  </div>
</section>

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
    width: 260px;
    flex-shrink: 0;
    display: flex;
    flex-direction: column;
    border-right: 1px solid var(--border);
    background: var(--bg-sidebar);
    min-height: 0;
  }

  .history-top {
    padding: 12px;
    display: flex;
    flex-direction: column;
    gap: 8px;
    border-bottom: 1px solid var(--border);
  }

  .history-title-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
  }

  .save-toggle {
    display: flex;
    align-items: center;
    gap: 7px;
    font-size: 12.5px;
    color: var(--text-secondary);
    cursor: pointer;
  }

  .save-toggle input {
    width: auto;
  }

  .history-search {
    width: 100%;
    padding: 6px 9px;
    font-size: 12.5px;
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
    gap: 5px;
  }

  .thread-item {
    display: flex;
    align-items: flex-start;
    gap: 4px;
    padding: 7px 8px;
    border-radius: 9px;
    border: 1px solid transparent;
    background: transparent;
  }

  .thread-item:hover {
    background: var(--bg-hover);
  }

  .thread-item.active {
    background: var(--bg-elevated);
    border-color: var(--border);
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

  .thread-title {
    font-size: 12.5px;
    font-weight: 600;
    color: var(--text);
  }

  .thread-meta {
    display: flex;
    gap: 4px;
    font-size: 11px;
    color: var(--text-secondary);
  }

  .thread-preview,
  .thread-snippet {
    font-size: 11.5px;
    color: var(--text-secondary);
  }

  .thread-snippet {
    color: var(--accent);
    overflow-wrap: anywhere;
  }

  .thread-actions {
    display: flex;
    gap: 2px;
    opacity: 0.7;
  }

  .thread-item:hover .thread-actions {
    opacity: 1;
  }

  .icon-btn {
    border: 0;
    background: transparent;
    color: var(--text-secondary);
    font-size: 11px;
    padding: 2px 4px;
    border-radius: 5px;
    cursor: pointer;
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
    padding: 18px 10px;
    font-size: 12px;
    color: var(--text-secondary);
    text-align: center;
    line-height: 1.45;
  }

  .history-footer {
    padding: 8px 12px;
    border-top: 1px solid var(--border);
    display: flex;
    justify-content: center;
  }

  .chat-panel {
    display: flex;
    min-height: 0;
    min-width: 0;
    flex: 1;
    flex-direction: column;
    overflow: hidden;
  }

  .chat-header,
  .chat-controls,
  .composer {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 12px 16px;
  }

  .chat-header {
    justify-content: space-between;
    border-bottom: 1px solid var(--border);
  }

  h2 {
    margin: 0;
    font-size: 19px;
  }

  .subtitle {
    margin: 4px 0 0;
    font-size: 12.5px;
    color: var(--text-secondary);
  }

  .chat-controls {
    flex-wrap: wrap;
    border-bottom: 1px solid var(--border);
    background: var(--bg-subtle);
  }

  .chat-controls label {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 13px;
  }

  .active-pill {
    background: var(--bg-elevated);
    border-color: var(--accent);
    color: var(--text);
  }

  .active-skills-bar {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 6px;
    padding: 6px 16px;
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
    max-width: min(380px, 55vw);
  }

  .toggle {
    margin-left: auto;
  }

  .toggle input {
    width: auto;
  }

  .error-banner {
    padding: 10px 16px;
    color: var(--red);
    background: rgba(220, 38, 38, 0.12);
    border-bottom: 1px solid rgba(220, 38, 38, 0.25);
    font-size: 13px;
  }

  .messages {
    display: flex;
    flex: 1;
    min-height: 0;
    flex-direction: column;
    gap: 12px;
    overflow-y: auto;
    padding: 18px;
  }

  .empty-state {
    display: flex;
    flex: 1;
    min-height: 180px;
    align-items: center;
    justify-content: center;
    flex-direction: column;
    gap: 4px;
    color: var(--text-secondary);
    text-align: center;
    padding: 0 18px;
  }

  .empty-state strong {
    color: var(--text);
  }

  .message {
    max-width: 92%;
    align-self: flex-start;
    padding: 11px 13px;
    border: 1px solid var(--border);
    border-radius: var(--radius);
    background: var(--bg-subtle);
  }

  .message.user {
    max-width: 82%;
    align-self: flex-end;
    background: var(--bg-elevated);
  }

  .message-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin-bottom: 5px;
  }

  .copy,
  .small {
    padding: 4px 8px;
    font-size: 11.5px;
  }

  .reply-status {
    color: var(--text-secondary);
    font-size: 12px;
  }

  .message-role {
    font-size: 11px;
    font-weight: 700;
    letter-spacing: 0.04em;
    text-transform: uppercase;
    color: var(--text-secondary);
  }

  .message-content {
    white-space: pre-wrap;
    overflow-wrap: anywhere;
    font-size: 14px;
    line-height: 1.5;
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

  .badge-ico {
    width: 12px;
    height: 12px;
    flex-shrink: 0;
  }

  .badge.unverified {
    color: var(--amber);
    background: rgba(217, 119, 6, 0.16);
  }

  .composer {
    align-items: flex-end;
    border-top: 1px solid var(--border);
  }

  textarea {
    flex: 1;
    min-height: 70px;
    resize: vertical;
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
