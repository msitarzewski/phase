<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { lucidApi, type TelemetryPayload } from "./api";
  import { streamChatMessage, type ChatEvidence, type ChatRequestMessage } from "./chatClient";
  import RichMessage from "./RichMessage.svelte";

  interface ChatMessage extends ChatRequestMessage {
    inHistory: boolean;
    evidence?: ChatEvidence | null;
    shardSummary?: string | null;
    status?: "streaming" | "complete" | "stopped" | "interrupted";
    statusMessage?: string | null;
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

  async function refreshTelemetry() {
    try {
      const next = await lucidApi.getTelemetry();
      if (!destroyed) telemetry = next;
    } catch {
      // Telemetry is advisory metadata; never block chat.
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
      !resident.some((r) => r === selectedModel || selectedModel.startsWith(`${r}:`) || r.startsWith(`${selectedModel}:`))
    ) {
      return null;
    }
    return summary;
  });

  onMount(() => {
    void refreshTelemetry();
  });

  onDestroy(() => {
    destroyed = true;
    activeRequest?.abort();
  });

  $effect(() => {
    if (models.length === 0) return;

    if (!initializedModel) {
      selectedModel =
        initialModel && models.includes(initialModel)
          ? initialModel
          : (models[0] ?? "");
      initializedModel = true;
    } else if (selectedModel && !models.includes(selectedModel)) {
      selectedModel = models[0] ?? "";
    } else if (!selectedModel && models.length > 0) {
      selectedModel = models[0];
    }
  });

  $effect(() => {
    const lastMessage = messages.at(-1);
    // Follow both text deltas and the badges/status added to the last reply.
    void lastMessage?.content;
    void lastMessage?.evidence;
    void lastMessage?.status;
    void lastMessage?.statusMessage;
    if (!messageList || !followReply) return;

    const frame = requestAnimationFrame(() => {
      if (followReply) messageList.scrollTop = messageList.scrollHeight;
    });
    return () => cancelAnimationFrame(frame);
  });

  function trackScroll() {
    followReply = messageList.scrollHeight - messageList.scrollTop - messageList.clientHeight <= 48;
  }

  function stop() {
    if (!activeRequest) return;
    stopping = true;
    activeRequest.abort();
  }

  async function send() {
    const content = draft.trim();
    if (!content || !selectedModel || busy) return;

    const request = new AbortController();
    activeRequest = request;
    busy = true;
    error = null;
    followReply = true;
    const requestMessages = messages
      .filter((message) => message.inHistory)
      .map(({ role, content }) => ({ role, content }));
    requestMessages.push({ role: "user", content });

    const turn = messages.length;
    messages.push(
      { role: "user", content, inHistory: false },
      { role: "assistant", content: "", inHistory: false, status: "streaming" },
    );
    const assistant = messages[turn + 1]!;
    draft = "";

    try {
      const effectiveLocalOnly = consumerMode ? false : localOnly;
      const reply = await streamChatMessage(selectedModel, requestMessages, effectiveLocalOnly, request.signal, (chunk) => {
        if (destroyed) return;
        if (chunk.status_message && !assistant.content) assistant.statusMessage = chunk.status_message;
        if (chunk.delta) {
          assistant.content += chunk.delta;
          assistant.statusMessage = null;
        }
        if (chunk.evidence) assistant.evidence = chunk.evidence;
      });
      if (destroyed) return;
      assistant.status = reply.cancelled ? "stopped" : "complete";
      assistant.evidence = reply.evidence;
      const isSharded =
        reply.evidence?.routed_via === "trusted-circle-sharded" ||
        reply.evidence?.trust_label === "trusted-circle-sharded";
      if (isSharded) {
        await refreshTelemetry();
        if (!destroyed) {
          assistant.shardSummary = buildShardSummary(telemetry);
        }
      }
      if (!reply.cancelled) {
        messages[turn]!.inHistory = true;
        assistant.inHistory = true;
      }
    } catch (cause) {
      if (destroyed) return;
      assistant.status = "interrupted";
      assistant.evidence = null;
      error = cause instanceof Error ? cause.message : String(cause);
    } finally {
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

  function clearHistory() {
    messages = [];
    error = null;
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

<section class="chat-panel" class:bare={bare} class:consumer={consumerMode} aria-label="LUCID chat">
  {#if !consumerMode}
    <header class="chat-header">
      <div>
        <h2 id="lucid-chat-title">Chat</h2>
        <p class="subtitle">Conversation history stays in memory for this session only.</p>
      </div>
      <div class="chat-header-actions">
        <button class="ghost" onclick={copyTranscript} disabled={busy || messages.length === 0}>
          Copy Transcript
        </button>
        <button class="ghost" onclick={clearHistory} disabled={busy || messages.length === 0}>
          Clear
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

    {#if !consumerMode}
      <label class="toggle">
        <input type="checkbox" bind:checked={localOnly} disabled={busy} />
        <span>Local Only</span>
      </label>
    {:else}
      <div class="chat-header-actions" style="margin-left: auto;">
        <button class="ghost" onclick={copyTranscript} disabled={busy || messages.length === 0}>
          Copy
        </button>
        <button class="ghost" onclick={clearHistory} disabled={busy || messages.length === 0}>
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

  {#if error}
    <div class="error-banner" role="alert">{error}</div>
  {/if}

  <div class="messages" bind:this={messageList} onscroll={trackScroll}>
    {#if messages.length === 0}
      <div class="empty-state">
        {#if consumerMode}
          <strong>Ready to chat</strong>
          <span>
            {#if torActive}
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
          <span>History is kept in memory only and sent with each turn to whichever local or enrolled circle device serves the selected model. Check "Local Only" to keep prompts on this device.</span>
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
  </div>

  <div class="composer">
    <textarea
      aria-label="Message"
      rows="3"
      placeholder="Message the selected model…"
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
</section>

<style>
  .chat-panel {
    display: flex;
    min-height: 0;
    flex: 1;
    flex-direction: column;
    overflow: hidden;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    box-shadow: var(--shadow);
  }

  .chat-panel.bare {
    border: none;
    border-radius: 0;
    box-shadow: none;
    background: transparent;
  }

  .chat-header,
  .chat-controls,
  .composer {
    display: flex;
    align-items: center;
    gap: 12px;
    padding: 14px 16px;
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

  select {
    min-width: 220px;
    max-width: min(420px, 60vw);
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

  .copy {
    padding: 3px 6px;
    font-size: 11px;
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

  @media (max-width: 640px) {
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
