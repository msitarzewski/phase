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
  const canContribute = $derived(
    !torActive &&
      (popoverState?.probe?.hardware.can_contribute ??
        Boolean(popoverState?.status.providing_enabled || popoverState?.status.cluster_enabled))
  );
  const isMacOs = $derived(popoverState?.probe?.hardware.os === "macos");

  interface DeviceRow {
    name: string;
    detail: string;
    status: "online" | "stale" | "offline";
  }

  function formatCirclePathDetail(path: string | null | undefined, online: boolean): string {
    if (!online) return "Circle · Offline";
    switch ((path ?? "").toLowerCase()) {
      case "direct":
        return "Circle · LAN";
      case "dcutr":
        return "Circle · Direct";
      case "relayed":
        return "Circle · Relayed";
      default:
        return "Circle · Online";
    }
  }

  const extraCirclePeers = $derived.by(() => {
    if (!popoverState) return [] as Array<{ peer_id: string; path: string | null; online: boolean }>;
    const rpcPeerSet = new Set(popoverState.cluster?.cluster_rpc_peers ?? []);
    const byId = new Map<string, { peer_id: string; path: string | null; online: boolean }>();
    for (const peer of popoverState.cluster?.connected_peers ?? []) {
      if (peer.authorized === true && !rpcPeerSet.has(peer.peer_id)) {
        byId.set(peer.peer_id, { peer_id: peer.peer_id, path: peer.path ?? null, online: true });
      }
    }
    for (const peerId of popoverState.cluster?.enrolled_peers ?? []) {
      if (!rpcPeerSet.has(peerId) && !byId.has(peerId)) {
        byId.set(peerId, { peer_id: peerId, path: null, online: false });
      }
    }
    return [...byId.values()].sort((a, b) => {
      if (a.online !== b.online) return a.online ? -1 : 1;
      return a.peer_id.localeCompare(b.peer_id);
    });
  });

  const onlineCircleCount = $derived.by(() => {
    if (!popoverState) return 0;
    const quorumList = popoverState.cluster?.quorum ?? [];
    const firstQuorum =
      quorumList.find((q) => q.helpers.some((h) => h.status === "online")) ?? quorumList[0];
    const onlineHelpers = (firstQuorum?.helpers ?? []).filter((h) => h.status === "online").length;
    const onlineExtra = extraCirclePeers.filter((p) => p.online).length;
    return onlineHelpers + onlineExtra;
  });

  const devices = $derived.by((): DeviceRow[] => {
    if (!popoverState) return [];
    const rows: DeviceRow[] = [];
    const localName =
      popoverState.cluster?.local_node?.device_name ??
      popoverState.status.device_name ??
      popoverState.probe?.hardware.device_name ??
      "This Device";
    const localExcluded = Boolean(
      popoverState.cluster?.cluster_exclude_local ?? popoverState.status.cluster_exclude_local
    );
    const localBytes = localExcluded
      ? 0
      : (popoverState.status.cluster_helper_budget_bytes ??
          popoverState.cluster?.local_node?.available_memory_bytes ??
          popoverState.probe?.hardware.recommended_max_model_bytes ??
          0);
    const localBackend = formatBackend(
      popoverState.cluster?.local_node?.backend ?? popoverState.probe?.hardware.gpu_backend ?? "cpu"
    );
    const localGb = Math.round(localBytes / GIB);
    if (canContribute) {
      rows.push({
        name: localName,
        detail: torActive
          ? "Tor Client Mode"
          : localExcluded
            ? "Coordinator only (excluded)"
            : localGb > 0
              ? `${localGb} GB · ${localBackend}`
              : "Client Mode",
        status: "online",
      });
    }

    const quorumList = popoverState.cluster?.quorum ?? [];
    const firstQuorum =
      quorumList.find((q) => q.helpers.some((h) => h.status === "online")) ?? quorumList[0];
    const peers = popoverState.cluster?.cluster_rpc_peers ?? [];
    const labels = popoverState.cluster?.peer_labels ?? popoverState.status.peer_labels ?? {};
    const peerMeta = popoverState.cluster?.peer_metadata ?? {};
    const helpers = firstQuorum?.helpers ?? [];

    for (let i = 0; i < Math.max(peers.length, helpers.length); i++) {
      const peerId = peers[i];
      const h = helpers[i];
      const meta = peerId ? peerMeta[peerId] : undefined;
      const name =
        (peerId && labels[peerId]) ||
        meta?.device_name ||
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
              : h?.status === "in_use"
                ? "In use by another computer"
                : "Offline";
      rows.push({
        name,
        detail,
        status: h?.status === "online" ? "online" : h?.status === "stale" ? "stale" : "offline",
      });
    }

    for (let i = 0; i < extraCirclePeers.length; i++) {
      const peer = extraCirclePeers[i];
      const meta = peerMeta[peer.peer_id];
      const name =
        labels[peer.peer_id] ||
        meta?.device_name ||
        (extraCirclePeers.length === 1 ? "Circle Device" : `Circle Device ${i + 1}`);
      rows.push({
        name,
        detail: meta?.hardware_summary
          ? `${meta.hardware_summary} · ${formatCirclePathDetail(peer.path, peer.online)}`
          : formatCirclePathDetail(peer.path, peer.online),
        status: peer.online ? "online" : "offline",
      });
    }
    return rows;
  });

  const totalPoolGb = $derived.by(() => {
    if (!popoverState) return 0;
    const localExcluded = Boolean(
      popoverState.cluster?.cluster_exclude_local ?? popoverState.status.cluster_exclude_local
    );
    let bytes =
      canContribute && !localExcluded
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
    action:
      | "open_main"
      | "open_chat"
      | "open_monitor"
      | "open_pair"
      | "open_onboarding"
      | "open_settings"
      | "quit"
  ) {
    try {
      await lucidApi.popoverAction(action);
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    }
  }
</script>

<div class="popover-frame">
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
            Client Mode · {onlineCircleCount > 0
              ? `${onlineCircleCount} in circle`
              : popoverState.status.state === "connected"
                ? "Connected"
                : "Ready"}
          {:else if totalPoolGb > 0}
            {popoverState.status.state === "connected" ? "Connected" : "Ready"} · {totalPoolGb} GB{extraCirclePeers.some((p) => p.online)
              ? ` · ${onlineCircleCount} in circle`
              : " pool"}
          {:else if onlineCircleCount > 0}
            {popoverState.status.state === "connected" ? "Connected" : "Ready"} · {onlineCircleCount} in circle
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

  <div class="section-label">{canContribute ? "MY DEVICES" : "MY CIRCLE"}</div>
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
      <div class="device-row muted">
        {popoverState ? (canContribute ? "Discovering hardware…" : "No circle joined yet") : "Starting…"}
      </div>
    {/each}
  </section>

  <nav class="action-list">
    <button class="action-row" onclick={() => runAction("open_chat")}>
      <span class="action-left">
        <span class="ico" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">
            <path d="M8.625 12a.375.375 0 1 1-.75 0 .375.375 0 0 1 .75 0Zm0 0H8.25m4.125 0a.375.375 0 1 1-.75 0 .375.375 0 0 1 .75 0Zm0 0H12m4.125 0a.375.375 0 1 1-.75 0 .375.375 0 0 1 .75 0Zm0 0h-.375M21 12c0 4.556-4.03 8.25-9 8.25a9.764 9.764 0 0 1-2.555-.337A5.972 5.972 0 0 1 5.41 20.97a5.969 5.969 0 0 1-.474-.065 4.48 4.48 0 0 0 .978-2.025c.09-.457-.133-.901-.467-1.226C3.93 16.178 3 14.189 3 12c0-4.556 4.03-8.25 9-8.25s9 3.694 9 8.25Z" />
          </svg>
        </span>
        <span>Open Chat</span>
      </span>
      {#if isMacOs}
        <span class="kbd">⌘K</span>
      {/if}
    </button>

    <button class="action-row" onclick={() => runAction("open_monitor")}>
      <span class="action-left">
        <span class="ico" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">
            <path d="M3 13.125C3 12.504 3.504 12 4.125 12h2.25c.621 0 1.125.504 1.125 1.125v6.75C7.5 20.496 6.996 21 6.375 21h-2.25A1.125 1.125 0 0 1 3 19.875v-6.75ZM9.75 8.625c0-.621.504-1.125 1.125-1.125h2.25c.621 0 1.125.504 1.125 1.125v11.25c0 .621-.504 1.125-1.125 1.125h-2.25a1.125 1.125 0 0 1-1.125-1.125V8.625ZM16.5 4.125c0-.621.504-1.125 1.125-1.125h2.25C20.496 3 21 3.504 21 4.125v15.75c0 .621-.504 1.125-1.125 1.125h-2.25a1.125 1.125 0 0 1-1.125-1.125V4.125Z" />
          </svg>
        </span>
        <span>Activity Monitor</span>
      </span>
    </button>

    <button class="action-row" onclick={() => runAction("open_pair")}>
      <span class="action-left">
        <span class="ico" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">
            <path d="M12 4.5v15m7.5-7.5h-15" />
          </svg>
        </span>
        <span>{canContribute ? "Add a Device…" : "Join a Circle…"}</span>
      </span>
      <span class="pill">{canContribute ? "Invite" : "Join"}</span>
    </button>

    {#if canContribute}
      <button class="action-row" onclick={() => runAction("open_onboarding")}>
        <span class="action-left">
          <span class="ico" aria-hidden="true">
            <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">
              <path d="M10.5 6h9.75M10.5 6a1.5 1.5 0 1 1-3 0m3 0a1.5 1.5 0 1 0-3 0M3.75 6H7.5m3 12h9.75m-9.75 0a1.5 1.5 0 0 1-3 0m3 0a1.5 1.5 0 0 0-3 0m-3.75 0H7.5m9-6h3.75m-3.75 0a1.5 1.5 0 0 1-3 0m3 0a1.5 1.5 0 0 0-3 0m-9.75 0h9.75" />
            </svg>
          </span>
          <span>Adjust Memory &amp; Disk…</span>
        </span>
      </button>
    {/if}

    <button class="action-row" onclick={() => runAction("open_settings")}>
      <span class="action-left">
        <span class="ico" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">
            <path d="M9.594 3.94c.09-.542.56-.94 1.11-.94h2.593c.55 0 1.02.398 1.11.94l.213 1.281c.063.374.313.686.645.87.074.04.147.083.22.127.325.196.72.257 1.075.124l1.217-.456a1.125 1.125 0 0 1 1.37.49l1.296 2.247a1.125 1.125 0 0 1-.26 1.431l-1.003.827c-.293.241-.438.613-.43.992a7.723 7.723 0 0 1 0 .255c-.008.378.137.75.43.991l1.004.827c.424.35.534.955.26 1.43l-1.298 2.247a1.125 1.125 0 0 1-1.369.491l-1.217-.456c-.355-.133-.75-.072-1.076.124a6.47 6.47 0 0 1-.22.128c-.331.183-.581.495-.644.869l-.213 1.281c-.09.543-.56.94-1.11.94h-2.594c-.55 0-1.019-.398-1.11-.94l-.213-1.281c-.062-.374-.312-.686-.644-.87a6.52 6.52 0 0 1-.22-.127c-.325-.196-.72-.257-1.076-.124l-1.217.456a1.125 1.125 0 0 1-1.369-.49l-1.297-2.247a1.125 1.125 0 0 1 .26-1.431l1.004-.827c.292-.24.437-.613.43-.991a6.932 6.932 0 0 1 0-.255c.007-.38-.138-.751-.43-.992l-1.004-.827a1.125 1.125 0 0 1-.26-1.43l1.297-2.247a1.125 1.125 0 0 1 1.37-.491l1.216.456c.356.133.751.072 1.076-.124.072-.044.146-.086.22-.128.332-.183.582-.495.644-.869l.214-1.28Z" />
            <path d="M15 12a3 3 0 1 1-6 0 3 3 0 0 1 6 0Z" />
          </svg>
        </span>
        <span>Settings…</span>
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
      <span class="foot-check" aria-hidden="true">
        {#if popoverState?.launch_at_login}
          <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
            <path d="m4.5 10.5 3.5 3.5 7.5-8" />
          </svg>
        {:else}
          <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.6">
            <circle cx="10" cy="10" r="6.5" />
          </svg>
        {/if}
      </span>
      <span>Launch at Login</span>
    </button>
    <button class="foot-btn quit" onclick={() => runAction("quit")}>Quit LUCID</button>
  </footer>
</div>
</div>

<style>
  :global(html),
  :global(body),
  :global(#app) {
    margin: 0;
    padding: 0;
    background: transparent !important;
    overflow: hidden;
    user-select: none;
    -webkit-user-select: none;
  }

  .popover-frame {
    height: 100vh;
    width: 100vw;
    box-sizing: border-box;
    padding: 6px 16px 22px 16px;
    background: transparent;
    overflow: hidden;
  }

  .popover-shell {
    height: 100%;
    box-sizing: border-box;
    padding: 13px;
    border-radius: 14px;
    border: 1px solid var(--pop-shell-border);
    background: var(--pop-shell-bg);
    box-shadow: var(--pop-shell-ring), var(--pop-shell-shadow);
    backdrop-filter: blur(24px) saturate(180%);
    -webkit-backdrop-filter: blur(24px) saturate(180%);
    color: var(--pop-text);
    overflow: hidden;
    display: flex;
    flex-direction: column;
    gap: 10px;
    font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", system-ui, sans-serif;
  }

  .pop-header {
    background: var(--pop-card-bg);
    border: 1px solid var(--pop-card-border);
    border-radius: 12px;
    padding: 11px 12px;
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
    color: var(--pop-tor-text);
    background: var(--pop-tor-bg);
    border: 1px solid var(--pop-tor-border);
    border-radius: 999px;
    padding: 3px 9px;
    white-space: nowrap;
  }

  .sync-pill {
    font-size: 11px;
    font-weight: 500;
    color: var(--pop-muted);
    background: var(--pop-pill-bg);
    border: 1px solid var(--pop-pill-border);
    border-radius: 999px;
    padding: 3px 9px;
    white-space: nowrap;
  }

  .dot {
    width: 9px;
    height: 9px;
    border-radius: 50%;
    background: #8e8e93;
    flex-shrink: 0;
  }

  .dot.small {
    width: 8px;
    height: 8px;
  }

  .dot.online {
    background: var(--green);
    box-shadow: 0 0 8px rgba(48, 209, 88, 0.45);
  }

  .dot.stale {
    background: var(--amber);
  }

  .brand {
    font-size: 14px;
    font-weight: 700;
    letter-spacing: 0.01em;
  }

  .sub {
    font-size: 11.5px;
    color: var(--pop-muted);
  }

  .switch-row {
    display: flex;
    align-items: center;
    gap: 7px;
  }

  .switch-label {
    font-size: 12px;
    color: var(--pop-pill-text);
  }

  .switch {
    width: 40px;
    height: 24px;
    border-radius: 999px;
    border: none;
    background: var(--pop-switch-off);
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
    box-shadow: 0 1px 4px rgba(0, 0, 0, 0.3);
    transform: translateX(0);
    transition: transform 0.16s ease;
  }

  .switch.on .knob {
    transform: translateX(16px);
  }

  .pop-error {
    font-size: 11.5px;
    color: var(--pop-err-text);
    background: var(--pop-err-bg);
    border-radius: 8px;
    padding: 6px 10px;
  }

  .section-label {
    font-size: 10.5px;
    font-weight: 600;
    letter-spacing: 0.08em;
    color: var(--pop-subtle);
    padding: 0 4px;
    margin-bottom: -4px;
  }

  .device-list {
    background: var(--pop-card-bg);
    border: 1px solid var(--pop-card-border);
    border-radius: 12px;
    padding: 2px 0;
    max-height: 128px;
    overflow-y: auto;
  }

  .device-row {
    display: flex;
    align-items: center;
    gap: 8px;
    padding: 7px 12px;
    font-size: 12.5px;
  }

  .device-row + .device-row {
    border-top: 1px solid var(--pop-row-divider);
  }

  .device-row.muted {
    color: var(--pop-subtle);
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
    color: var(--pop-muted);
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
    color: var(--pop-text);
    padding: 7px 10px;
    border-radius: 9px;
    font-size: 13px;
    cursor: pointer;
    text-align: left;
    transition: background 110ms ease;
  }

  .action-row:hover {
    background: var(--pop-hover);
  }

  .action-left {
    display: flex;
    align-items: center;
    gap: 9px;
  }

  .ico {
    width: 16px;
    height: 16px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    opacity: 0.78;
    flex-shrink: 0;
  }

  .ico svg {
    width: 15px;
    height: 15px;
    display: block;
  }

  .foot-check {
    width: 13px;
    height: 13px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }

  .foot-check svg {
    width: 13px;
    height: 13px;
    display: block;
  }

  .kbd {
    font-size: 11.5px;
    color: var(--pop-subtle);
  }

  .pill {
    font-size: 10.5px;
    color: var(--pop-pill-text);
    background: var(--pop-pill-bg);
    padding: 2px 8px;
    border-radius: 999px;
  }

  .pop-footer {
    display: flex;
    justify-content: space-between;
    align-items: center;
    border-top: 1px solid var(--pop-divider);
    padding-top: 8px;
    margin-top: auto;
  }

  .foot-btn {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    background: transparent;
    border: none;
    color: var(--pop-muted);
    font-size: 12px;
    padding: 4px 6px;
    border-radius: 6px;
    cursor: pointer;
  }

  .foot-btn:hover:not(:disabled) {
    color: var(--pop-text);
    background: var(--pop-hover);
  }

  .foot-btn.checked {
    color: var(--pop-text);
  }

  .foot-btn.quit:hover {
    color: var(--pop-quit-hover);
  }
</style>
