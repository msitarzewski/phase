<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { listen, type UnlistenFn } from "@tauri-apps/api/event";
  import { getCurrentWindow } from "@tauri-apps/api/window";
  import { lucidApi, type PopoverStatePayload } from "./api";

  const GIB = 1024 ** 3;

  let popoverState = $state<PopoverStatePayload | null>(null);
  let busy = $state(false);
  let pendingSharing = $state<boolean | null>(null);
  let error = $state<string | null>(null);
  let unlistenOpened: UnlistenFn | null = null;
  let pollTimer: ReturnType<typeof setInterval> | null = null;
  let retryTimer: ReturnType<typeof setTimeout> | null = null;
  let inFlightRefresh = false;

  async function refresh() {
    if (inFlightRefresh) return;
    inFlightRefresh = true;
    try {
      const next = await lucidApi.getPopoverState();
      // Preserve last known probe/cluster snapshots if a transient poll timed out.
      popoverState = popoverState
        ? {
            ...next,
            probe: next.probe ?? popoverState.probe,
            cluster: next.cluster ?? popoverState.cluster,
          }
        : next;
      error = null;
      if (retryTimer) {
        clearTimeout(retryTimer);
        retryTimer = null;
      }
    } catch (err) {
      if (popoverState) {
        error = err instanceof Error ? err.message : String(err);
      } else if (!retryTimer) {
        // Cold boot: daemon may still be binding; retry quietly every second until ready.
        retryTimer = setTimeout(() => {
          retryTimer = null;
          void refresh();
        }, 1000);
      }
    } finally {
      inFlightRefresh = false;
    }
  }

  onMount(async () => {
    unlistenOpened = await listen("lucid-popover-opened", () => {
      void refresh();
    });
    await refresh();
    let hiddenTicks = 0;
    pollTimer = setInterval(() => {
      if (!document.hidden) {
        hiddenTicks = 0;
        void refresh();
      } else {
        // Keep state warm every ~15s even while hidden so opening is always instant.
        hiddenTicks += 1;
        if (hiddenTicks >= 4) {
          hiddenTicks = 0;
          void refresh();
        }
      }
    }, 4000);
    window.addEventListener("keydown", handleKeydown);
  });

  onDestroy(() => {
    if (unlistenOpened) unlistenOpened();
    if (pollTimer) clearInterval(pollTimer);
    if (retryTimer) clearTimeout(retryTimer);
    window.removeEventListener("keydown", handleKeydown);
  });

  function handleKeydown(e: KeyboardEvent) {
    if (e.key === "Escape") {
      void getCurrentWindow().hide();
    } else if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      void runAction("open_chat");
    }
  }

  const sharingOn = $derived(
    pendingSharing !== null
      ? pendingSharing
      : Boolean(
          popoverState &&
            (popoverState.status.providing_enabled || popoverState.status.cluster_enabled) &&
            !popoverState.status.policy.manual_pause
        )
  );

  const torActive = $derived(Boolean(popoverState?.status.tor_socks5_active));
  const canContribute = $derived(!torActive && (popoverState?.probe?.hardware.can_contribute ?? true));

  interface DeviceRow {
    name: string;
    detail: string;
    status: "online" | "stale" | "offline";
  }

  const devices = $derived.by((): DeviceRow[] => {
    if (!popoverState) return [];
    const rows: DeviceRow[] = [];
    const localName =
      popoverState.cluster?.local_node?.device_name ??
      popoverState.status.device_name ??
      popoverState.probe?.hardware.device_name ??
      "This Device";
    const localBytes =
      popoverState.status.cluster_helper_budget_bytes ??
      popoverState.cluster?.local_node?.available_memory_bytes ??
      popoverState.probe?.hardware.recommended_max_model_bytes ??
      0;
    const localBackend = formatBackend(
      popoverState.cluster?.local_node?.backend ?? popoverState.probe?.hardware.gpu_backend ?? "cpu"
    );
    const localGb = Math.round(localBytes / GIB);
    rows.push({
      name: localName,
      detail: torActive
        ? "Tor Client Mode"
        : canContribute && localGb > 0
          ? `${localGb} GB · ${localBackend}`
          : "Client Mode",
      status: "online",
    });

    const quorumList = popoverState.cluster?.quorum ?? [];
    const firstQuorum =
      quorumList.find((q) => q.helpers.some((h) => h.status === "online")) ?? quorumList[0];
    const peers = popoverState.cluster?.cluster_rpc_peers ?? [];
    const labels = popoverState.cluster?.peer_labels ?? popoverState.status.peer_labels ?? {};
    const helpers = firstQuorum?.helpers ?? [];

    for (let i = 0; i < Math.max(peers.length, helpers.length); i++) {
      const peerId = peers[i];
      const h = helpers[i];
      const name =
        (peerId && labels[peerId]) ||
        h?.label ||
        `Device ${i + 2}`;
      const gb = h?.usable_bytes ? Math.round(h.usable_bytes / GIB) : 0;
      const backend = h?.backend ? formatBackend(h.backend) : "";
      const detail =
        h?.status === "online"
          ? [gb > 0 ? `${gb} GB` : null, backend || null].filter(Boolean).join(" · ") || "Online"
          : h?.status === "update_required"
            ? "Update needed"
            : h?.status === "refused"
              ? "Paused"
              : "Offline";
      rows.push({
        name,
        detail,
        status: h?.status === "online" ? "online" : h?.status === "stale" ? "stale" : "offline",
      });
    }
    return rows;
  });

  const totalPoolGb = $derived.by(() => {
    if (!popoverState) return 0;
    let bytes = canContribute
      ? (popoverState.status.cluster_helper_budget_bytes ??
          popoverState.cluster?.local_node?.available_memory_bytes ??
          0)
      : 0;
    for (const h of popoverState.cluster?.quorum?.[0]?.helpers ?? []) {
      if (h.status === "online" && h.usable_bytes) {
        bytes += h.usable_bytes;
      }
    }
    return Math.round(bytes / GIB);
  });

  function formatBackend(b: string): string {
    switch (b.toLowerCase()) {
      case "metal":
        return "Metal";
      case "cuda":
        return "CUDA";
      case "vulkan":
        return "Vulkan";
      case "rocm":
        return "ROCm";
      default:
        return "CPU";
    }
  }

  async function handleToggleSharing() {
    if (busy || !popoverState) return;
    const target = !sharingOn;
    busy = true;
    pendingSharing = target;
    try {
      const nextStatus = await lucidApi.toggleSharing(target);
      if (popoverState && nextStatus) {
        popoverState = { ...popoverState, status: nextStatus };
      }
      await refresh();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      pendingSharing = null;
      busy = false;
    }
  }

  async function handleToggleAutostart() {
    if (busy || !popoverState) return;
    busy = true;
    try {
      const enabled = await lucidApi.setLaunchAtLogin(!popoverState.launch_at_login);
      popoverState = { ...popoverState, launch_at_login: enabled };
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function runAction(
    action: "open_main" | "open_chat" | "open_monitor" | "open_pair" | "open_onboarding" | "quit"
  ) {
    try {
      await lucidApi.popoverAction(action);
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }
</script>

<div class="popover-shell">
  <header class="pop-header">
    <div class="brand-wrap">
      <span
        class="dot"
        class:online={popoverState?.status.state === "connected" || popoverState?.status.running}
      ></span>
      <div>
        <div class="brand">LUCID</div>
        <div class="sub">
          {#if pendingSharing !== null}
            {pendingSharing ? "Enabling sharing…" : "Pausing sharing…"}
          {:else if !popoverState}
            Starting…
          {:else if torActive}
            Tor SOCKS5 · {popoverState.status.state === "connected" ? "Protected" : "Ready"}
          {:else if !canContribute}
            Client Mode · {popoverState.status.state === "connected" ? "Connected" : "Ready"}
          {:else if totalPoolGb > 0}
            {popoverState.status.state === "connected" ? "Connected" : "Ready"} · {totalPoolGb} GB pool
          {:else}
            {popoverState.status.state === "connected" ? "Connected" : "Ready"}
          {/if}
        </div>
      </div>
    </div>

    {#if !popoverState}
      <span class="sync-pill">Syncing…</span>
    {:else if torActive}
      <span class="tor-pill">Tor Protected</span>
    {:else if canContribute}
      <label class="switch-row">
        <span class="switch-label">Sharing</span>
        <button
          type="button"
          role="switch"
          aria-checked={sharingOn}
          class="switch"
          class:on={sharingOn}
          disabled={busy}
          onclick={handleToggleSharing}
          aria-label="Toggle compute sharing"
        >
          <span class="knob"></span>
        </button>
      </label>
    {/if}
  </header>

  {#if error}
    <div class="pop-error">{error}</div>
  {/if}

  <div class="section-label">MY DEVICES</div>
  <section class="device-list">
    {#each devices as d}
      <div class="device-row">
        <span
          class="dot small"
          class:online={d.status === "online"}
          class:stale={d.status === "stale"}
        ></span>
        <span class="device-name">{d.name}</span>
        <span class="device-meta">{d.detail}</span>
      </div>
    {:else}
      <div class="device-row muted">Discovering hardware…</div>
    {/each}
  </section>

  <nav class="action-list">
    <button class="action-row" onclick={() => runAction("open_chat")}>
      <span class="action-left">
        <span class="ico">💬</span>
        <span>Open Chat</span>
      </span>
      <span class="kbd">⌘K</span>
    </button>

    <button class="action-row" onclick={() => runAction("open_monitor")}>
      <span class="action-left">
        <span class="ico">📈</span>
        <span>Activity Monitor</span>
      </span>
    </button>

    <button class="action-row" onclick={() => runAction("open_pair")}>
      <span class="action-left">
        <span class="ico">＋</span>
        <span>Add a Device…</span>
      </span>
      <span class="pill">Invite</span>
    </button>

    {#if !torActive}
      <button class="action-row" onclick={() => runAction("open_onboarding")}>
        <span class="action-left">
          <span class="ico">🎚</span>
          <span>Adjust Memory &amp; Disk…</span>
        </span>
      </button>
    {/if}

    <button class="action-row" onclick={() => runAction("open_main")}>
      <span class="action-left">
        <span class="ico">⚙</span>
        <span>Models &amp; Settings…</span>
      </span>
    </button>
  </nav>

  <footer class="pop-footer">
    <button
      class="foot-btn"
      class:checked={popoverState?.launch_at_login}
      disabled={busy || !popoverState}
      onclick={handleToggleAutostart}
    >
      {popoverState?.launch_at_login ? "✓" : "○"} Launch at Login
    </button>
    <button class="foot-btn quit" onclick={() => runAction("quit")}>Quit LUCID</button>
  </footer>
</div>

<style>
  :global(html),
  :global(body) {
    margin: 0;
    padding: 0;
    background: #1b1c20;
    overflow: hidden;
    user-select: none;
    -webkit-user-select: none;
  }

  .popover-shell {
    height: 100vh;
    box-sizing: border-box;
    padding: 12px;
    background: linear-gradient(180deg, #222328 0%, #191a1e 100%);
    color: #f5f5f7;
    display: flex;
    flex-direction: column;
    gap: 10px;
    font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", system-ui, sans-serif;
  }

  .pop-header {
    background: rgba(255, 255, 255, 0.05);
    border: 1px solid rgba(255, 255, 255, 0.08);
    border-radius: 12px;
    padding: 10px 12px;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }

  .brand-wrap {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .tor-pill {
    font-size: 11px;
    font-weight: 600;
    color: #e9d5ff;
    background: rgba(147, 51, 234, 0.24);
    border: 1px solid rgba(192, 132, 252, 0.42);
    border-radius: 999px;
    padding: 3px 9px;
    white-space: nowrap;
  }

  .sync-pill {
    font-size: 11px;
    font-weight: 500;
    color: rgba(235, 235, 245, 0.62);
    background: rgba(255, 255, 255, 0.06);
    border: 1px solid rgba(255, 255, 255, 0.1);
    border-radius: 999px;
    padding: 3px 9px;
    white-space: nowrap;
  }

  .dot {
    width: 9px;
    height: 9px;
    border-radius: 50%;
    background: #636366;
    flex-shrink: 0;
  }

  .dot.small {
    width: 8px;
    height: 8px;
  }

  .dot.online {
    background: #30d158;
    box-shadow: 0 0 8px rgba(48, 209, 88, 0.6);
  }

  .dot.stale {
    background: #ffd60a;
  }

  .brand {
    font-size: 14px;
    font-weight: 700;
    letter-spacing: 0.01em;
  }

  .sub {
    font-size: 11.5px;
    color: rgba(235, 235, 245, 0.62);
  }

  .switch-row {
    display: flex;
    align-items: center;
    gap: 7px;
  }

  .switch-label {
    font-size: 12px;
    color: rgba(235, 235, 245, 0.78);
  }

  .switch {
    width: 40px;
    height: 24px;
    border-radius: 999px;
    border: none;
    background: rgba(120, 120, 128, 0.42);
    padding: 2px;
    position: relative;
    cursor: pointer;
    transition: background 0.16s ease;
  }

  .switch.on {
    background: #30d158;
  }

  .knob {
    display: block;
    width: 20px;
    height: 20px;
    border-radius: 50%;
    background: #ffffff;
    box-shadow: 0 1px 4px rgba(0, 0, 0, 0.35);
    transform: translateX(0);
    transition: transform 0.16s ease;
  }

  .switch.on .knob {
    transform: translateX(16px);
  }

  .pop-error {
    font-size: 11.5px;
    color: #ff9f0a;
    background: rgba(255, 159, 10, 0.12);
    border-radius: 8px;
    padding: 6px 10px;
  }

  .section-label {
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.08em;
    color: rgba(235, 235, 245, 0.46);
    padding: 0 4px;
    margin-bottom: -4px;
  }

  .device-list {
    background: rgba(255, 255, 255, 0.04);
    border: 1px solid rgba(255, 255, 255, 0.07);
    border-radius: 11px;
    padding: 4px 0;
    max-height: 128px;
    overflow-y: auto;
  }

  .device-row {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 6px 10px;
    font-size: 12.5px;
  }

  .device-row.muted {
    color: rgba(235, 235, 245, 0.5);
  }

  .device-name {
    flex: 1;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-weight: 500;
  }

  .device-meta {
    font-size: 11.5px;
    color: rgba(235, 235, 245, 0.55);
    flex-shrink: 0;
    font-variant-numeric: tabular-nums;
  }

  .action-list {
    display: flex;
    flex-direction: column;
    gap: 2px;
    flex: 1;
  }

  .action-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    width: 100%;
    background: transparent;
    border: none;
    color: #f5f5f7;
    padding: 7px 10px;
    border-radius: 8px;
    font-size: 13px;
    cursor: pointer;
    text-align: left;
  }

  .action-row:hover {
    background: rgba(255, 255, 255, 0.09);
  }

  .action-left {
    display: flex;
    align-items: center;
    gap: 9px;
  }

  .ico {
    width: 18px;
    text-align: center;
    font-size: 13px;
    opacity: 0.85;
  }

  .kbd {
    font-size: 11.5px;
    color: rgba(235, 235, 245, 0.45);
  }

  .pill {
    font-size: 10.5px;
    color: rgba(235, 235, 245, 0.72);
    background: rgba(255, 255, 255, 0.1);
    padding: 2px 8px;
    border-radius: 999px;
  }

  .pop-footer {
    display: flex;
    justify-content: space-between;
    align-items: center;
    border-top: 1px solid rgba(255, 255, 255, 0.08);
    padding-top: 8px;
    margin-top: auto;
  }

  .foot-btn {
    background: transparent;
    border: none;
    color: rgba(235, 235, 245, 0.62);
    font-size: 12px;
    padding: 4px 6px;
    border-radius: 6px;
    cursor: pointer;
  }

  .foot-btn:hover:not(:disabled) {
    color: #ffffff;
    background: rgba(255, 255, 255, 0.08);
  }

  .foot-btn.checked {
    color: rgba(235, 235, 245, 0.9);
  }

  .foot-btn.quit:hover {
    color: #ff6961;
  }
</style>
