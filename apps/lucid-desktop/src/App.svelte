<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import { open as openDialog } from "@tauri-apps/plugin-dialog";
  import {
    applyDocumentTheme,
    lucidApi,
    type OverviewPayload,
    type ModelEntry,
    type InviteResponse,
    type ClusterQuorumModel,
    type ClusterStatusResponse,
    type PeerEntry,
    type DesktopUpdateCheck,
    type ThemePreference,
  } from "./lib/api";
  import {
    connectionPathLabel,
    enrollmentLabel,
    formatBytes,
    shortPeerId,
    sourceLabel,
    statusPillText,
  } from "./lib/format";
  import ChatPanel from "./lib/ChatPanel.svelte";
  import OnboardingSheet from "./lib/OnboardingSheet.svelte";

  let overview = $state<OverviewPayload | null>(null);
  let loading = $state(true);
  let busy = $state(false);
  let runtimeBusy = $state(false);
  let errorBanner = $state<string | null>(null);
  let toast = $state<string | null>(null);

  let search = $state("");
  let filter = $state<"all" | "local" | "sharing">("all");
  let selectedId = $state<string | null>(null);
  let showDetails = $state(false);

  // Modals / Sheets
  let showJoinModal = $state(false);
  let joinInput = $state("");
  let showInviteModal = $state(false);
  let activeInvite = $state<InviteResponse | null>(null);
  let showPeersModal = $state(false);
  let showClusterModal = $state(false);
  let clusterResponse = $state<ClusterStatusResponse | null>(null);
  let clusterLoading = $state(false);
  let clusterError = $state<string | null>(null);
  let clusterRequest = 0;
  let clusterPollInFlight = false;
  const HELPER_BUDGET_PRESETS_GB = [4, 8, 12, 16, 24, 32, 64] as const;
  const GIB_BYTES = 1024 * 1024 * 1024;
  const MAX_HELPER_BUDGET_GB = 1024;

  let clusterSelectedPeers = $state<Record<string, boolean>>({});
  let peerLabelsDraft = $state<Record<string, string>>({});
  let showAdjustOnboarding = $state(false);
  let clusterSplitDraft = $state("");
  let clusterAutoSplit = $state(true);
  let clusterHelperBudgetPreset = $state<string>("auto");
  let clusterHelperBudgetCustomGb = $state<string>("");
  let savingHelperBudget = $state(false);
  let rebalancing = $state(false);
  let clusterStatus = $derived(clusterResponse?.status ?? null);
  let clusterQuorum = $derived(clusterStatus?.quorum ?? clusterResponse?.quorum ?? []);
  let clusterHelperCandidates = $derived.by(() => {
    const map = new Map<string, PeerEntry>();
    for (const peer of clusterStatus?.connected_peers ?? []) {
      if (peer.authorized === true) {
        map.set(peer.peer_id, peer);
      }
    }
    for (const savedId of clusterStatus?.cluster_rpc_peers ?? []) {
      if (!map.has(savedId)) {
        map.set(savedId, { peer_id: savedId, path: null, authorized: true });
      }
    }
    return [...map.values()];
  });
  let clusterMemory = $derived(formatBytes(clusterStatus?.local_node?.available_memory_bytes ?? 0, true));
  let deviceEnrollment = $derived(enrollmentLabel(overview?.status.enrollment?.state));
  let showSettingsModal = $state(false);
  let showChatModal = $state(false);
  let chatInitialModel = $state<string | null>(null);
  let chatModels = $derived(
    (overview?.models ?? [])
      .filter((m) => m.can_request || m.available_locally)
      .map((m) => m.name),
  );

  // Permission-first modal before enabling providing or installing runtime
  let pendingProvideModel = $state<ModelEntry | null>(null);
  let chatUrlDraft = $state("http://localhost:3000");
  let pendingContextSize = $state<number | null>(null);
  let contextSizeError = $state<string | null>(null);
  let pendingKvCacheQ8 = $state<boolean | null>(null);
  let themePref = $state<ThemePreference>("system");
  let savingTheme = $state(false);
  let kvCacheQ8Error = $state<string | null>(null);
  let updateCheck = $state<DesktopUpdateCheck | null>(null);
  let checkingUpdate = $state(false);
  let installingUpdate = $state(false);
  let updateNotice = $state<string | null>(null);

  let pollTimer: ReturnType<typeof setInterval> | null = null;
  let unlistenDeepLink: (() => void) | null = null;
  let unlistenPopoverAction: (() => void) | null = null;

  function showToast(msg: string) {
    toast = msg;
    setTimeout(() => {
      if (toast === msg) toast = null;
    }, 3200);
  }

  async function refresh(silent = false) {
    try {
      const data = await lucidApi.getOverview();
      overview = data;
      if (!showSettingsModal) chatUrlDraft = data.status.chat_app_url;
      if (!selectedId || !data.models.some((m) => m.id === selectedId)) {
        selectedId = data.models[0]?.id ?? null;
      }
      if (!silent) errorBanner = null;
    } catch (err) {
      if (!silent) {
        errorBanner = err instanceof Error ? err.message : String(err);
      }
    } finally {
      loading = false;
    }
  }

  function formatVersionLabel(version: string): string {
    const trimmed = version.trim();
    return trimmed.startsWith("v") ? trimmed : `v${trimmed}`;
  }

  async function handleCheckForUpdate(silent = false) {
    checkingUpdate = true;
    try {
      const res = await lucidApi.checkForUpdate();
      updateCheck = res;
      if (!silent) {
        updateNotice = res.update_available
          ? `New release available: ${res.latest_tag}`
          : `You are up to date (${formatVersionLabel(res.current_version)}).`;
      }
    } catch (err) {
      if (!silent) {
        updateNotice = err instanceof Error ? err.message : String(err);
      }
    } finally {
      checkingUpdate = false;
    }
  }

  async function handleInstallUpdate() {
    if (!updateCheck) return;
    installingUpdate = true;
    updateNotice = "Downloading and verifying SHA-256 + code signature…";
    try {
      const res = await lucidApi.installUpdate(updateCheck.latest_tag);
      updateNotice = res.detail;
      showToast(res.installed ? `Installed ${res.tag} — reopen LUCID` : `Verified ${res.asset_name}`);
    } catch (err) {
      updateNotice = err instanceof Error ? err.message : String(err);
    } finally {
      installingUpdate = false;
    }
  }

  onMount(async () => {
    void lucidApi
      .getTheme()
      .then((t) => {
        themePref = t;
        applyDocumentTheme(t);
      })
      .catch(() => {});
    await refresh();
    if (!overview?.status.tor_socks5_active) {
      void handleCheckForUpdate(true);
    }
    pollTimer = setInterval(() => {
      if (document.hidden) return;
      void refresh(true);
      if (showClusterModal || showSettingsModal) void loadClusterStatus(true);
    }, 10000);

    unlistenDeepLink = await listen<string>("lucid-invitation", (event) => {
      if (typeof event.payload === "string" && event.payload.trim().length > 0) {
        joinInput = event.payload.trim();
        showJoinModal = true;
      }
    });

    unlistenPopoverAction = await listen<string>("lucid-popover-action", (event) => {
      const action = event.payload;
      if (action === "chat") {
        showChatModal = true;
      } else if (action === "pair") {
        showJoinModal = true;
      } else if (action === "onboarding") {
        showAdjustOnboarding = true;
      }
    });
  });

  onDestroy(() => {
    if (pollTimer) clearInterval(pollTimer);
    if (unlistenDeepLink) unlistenDeepLink();
    if (unlistenPopoverAction) unlistenPopoverAction();
  });

  let filteredModels = $derived.by(() => {
    const list = overview?.models ?? [];
    const q = search.trim().toLowerCase();
    return list.filter((m) => {
      if (filter === "local" && !m.on_device) return false;
      if (filter === "sharing" && !m.providing) return false;
      if (q && !m.name.toLowerCase().includes(q)) return false;
      return true;
    });
  });

  let selectedModel = $derived.by(() => {
    const list = overview?.models ?? [];
    return list.find((m) => m.id === selectedId) ?? null;
  });

  let showOnboarding = $derived.by(() => {
    if (!overview || !overview.probe) return false;
    return !overview.status.onboarding_completed;
  });

  async function copyText(text: string, label: string) {
    try {
      await navigator.clipboard.writeText(text);
      showToast(`Copied ${label}`);
    } catch {
      errorBanner = `Could not copy ${label} to clipboard.`;
    }
  }

  async function handleAddFolder() {
    try {
      const picked = await openDialog({
        directory: true,
        multiple: false,
        title: "Choose a folder containing .gguf models",
      });
      if (typeof picked !== "string" || !picked) return;
      busy = true;
      errorBanner = null;
      overview = await lucidApi.addModelFolder(picked);
      showToast("Model folder added");
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function handleRemoveFolder(path: string) {
    try {
      busy = true;
      overview = await lucidApi.removeModelFolder(path);
      showToast("Folder removed");
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  function requestToggleProvide(model: ModelEntry) {
    if (model.providing) {
      void applyProvide(model, false);
    } else {
      // Always ask explicit permission before sharing compute or installing runtime.
      pendingProvideModel = model;
    }
  }

  async function applyProvide(model: ModelEntry, enable: boolean) {
    try {
      busy = true;
      errorBanner = null;
      if (enable && overview?.probe && overview.probe.runtime.status !== "ready") {
        runtimeBusy = true;
        const action =
          overview.probe.runtime.status === "detected_unpinned"
            ? "pin_detected"
            : "download_pinned";
        await lucidApi.setupRuntime(action, true);
        runtimeBusy = false;
      }
      const res = await lucidApi.setProvidePermission(
        model.name,
        enable,
        enable,
        true,
        model.local_path
      );
      pendingProvideModel = null;
      if (res.restart_required) {
        overview = await lucidApi.restartDaemon();
        showToast(`Now providing ${model.name}`);
      } else {
        await refresh();
        showToast(enable ? `Now providing ${model.name}` : `Stopped providing ${model.name}`);
      }
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
      runtimeBusy = false;
    }
  }

  async function handleCompleteOnboarding(args: {
    sharing_enabled: boolean;
    memory_budget_bytes: number | null;
    disk_budget_bytes: number | null;
    device_name: string | null;
    open_pairing?: boolean;
  }) {
    try {
      busy = true;
      errorBanner = null;
      overview = await lucidApi.completeOnboarding({
        sharing_enabled: args.sharing_enabled,
        memory_budget_bytes: args.memory_budget_bytes,
        disk_budget_bytes: args.disk_budget_bytes,
        device_name: args.device_name,
      });
      showAdjustOnboarding = false;
      if (args.open_pairing) {
        showJoinModal = true;
      }
      showToast(
        args.sharing_enabled
          ? "LUCID is ready — running quietly in your menubar"
          : "LUCID is ready in Client Mode"
      );
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
      runtimeBusy = false;
    }
  }

  async function handleCreateInvite() {
    try {
      busy = true;
      errorBanner = null;
      activeInvite = await lucidApi.createInvite(1800);
      showInviteModal = true;
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function handleJoinInvite() {
    if (!joinInput.trim()) return;
    try {
      busy = true;
      errorBanner = null;
      await lucidApi.joinInvite(joinInput.trim());
      joinInput = "";
      showJoinModal = false;
      showToast("Join request sent — waiting for approval");
      await refresh();
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function handleTogglePolicy(
    patch: {
      manual_pause?: boolean;
      auto_pause_on_battery?: boolean;
      thermal_limit_c?: number | null;
      chat_app_url?: string;
    },
    label: string
  ) {
    try {
      busy = true;
      await lucidApi.updateSettings(patch);
      await refresh();
      showToast(label);
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function handleContextSizeChange(size: number) {
    pendingContextSize = size;
    contextSizeError = null;
    try {
      const status = await lucidApi.updateSettings({ llama_ctx_size: size });
      if (overview) overview = { ...overview, status };
      showToast("Context window updated");
    } catch (err) {
      contextSizeError = err instanceof Error ? err.message : String(err);
      await refresh(true);
    } finally {
      pendingContextSize = null;
    }
  }

  async function handleKvCacheQ8Change(enabled: boolean) {
    pendingKvCacheQ8 = enabled;
    kvCacheQ8Error = null;
    try {
      const status = await lucidApi.updateSettings({ llama_kv_cache_q8: enabled });
      if (overview) overview = { ...overview, status };
      showToast(enabled ? "Quantized KV cache (q8_0) enabled" : "Quantized KV cache disabled");
    } catch (err) {
      kvCacheQ8Error = err instanceof Error ? err.message : String(err);
      await refresh(true);
    } finally {
      pendingKvCacheQ8 = null;
    }
  }

  function formatSliceCount(slices: number): string {
    return slices === 1 ? "1 slice" : `${slices} slices`;
  }

  function formatSliceSize(bytes: number): string {
    if (!Number.isFinite(bytes) || bytes <= 0) return "—";
    if (bytes >= GIB_BYTES) {
      return `~${(bytes / GIB_BYTES).toFixed(1)} GB/slice`;
    }
    return `~${formatBytes(bytes)}/slice`;
  }

  function quorumBadgeText(item: ClusterQuorumModel): string {
    switch (item.state) {
      case "ready":
        return `${item.online_slices} / ${item.required_slices} slices ready`;
      case "waiting": {
        const needed = Math.max(0, item.required_slices - item.online_slices);
        return `${item.online_slices} / ${item.required_slices} slices online — waiting for ${needed} more`;
      }
      case "loading":
        return `Loading ${item.online_slices} / ${item.required_slices} slices…`;
      case "blocked":
        return item.reason ? `Blocked · ${item.reason}` : "Blocked";
      default:
        return `${item.online_slices} / ${item.required_slices} slices · ${item.state}`;
    }
  }

  function quorumProgressPct(item: ClusterQuorumModel): number {
    if (!Number.isFinite(item.required_slices) || item.required_slices <= 0) return 0;
    return Math.max(0, Math.min(100, Math.round((item.online_slices / item.required_slices) * 100)));
  }

  function helperStatusTag(status: string): string {
    switch (status) {
      case "online":
        return "";
      case "stale":
        return " · stale";
      case "refused":
        return " · refused";
      case "update_required":
        return " · update required";
      default:
        return status ? ` · ${status}` : "";
    }
  }

  async function handleOpenChat(model: ModelEntry) {
    try {
      await lucidApi.openChat(model.id);
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    }
  }

  async function handleOpenMonitor() {
    try {
      await lucidApi.openMonitorWindow();
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    }
  }

  async function handleThemeChange(next: ThemePreference) {
    if (next === themePref || savingTheme) return;
    const prev = themePref;
    themePref = next;
    applyDocumentTheme(next);
    savingTheme = true;
    try {
      const saved = await lucidApi.setTheme(next);
      themePref = saved;
      applyDocumentTheme(saved);
    } catch {
      themePref = prev;
      applyDocumentTheme(prev);
      showToast("Could not update appearance preference.");
    } finally {
      savingTheme = false;
    }
  }

  function handleOpenSettings() {
    chatUrlDraft = overview?.status.chat_app_url ?? chatUrlDraft;
    showSettingsModal = true;
    void loadClusterStatus(true);
  }

  function handleOpenCluster() {
    showClusterModal = true;
    void loadClusterStatus();
  }

  function handleCloseCluster() {
    showClusterModal = false;
    clusterRequest += 1;
    clusterLoading = false;
  }

  async function loadClusterStatus(preserveDrafts = false) {
    if (preserveDrafts && (clusterLoading || clusterPollInFlight)) return;
    const request = ++clusterRequest;
    if (preserveDrafts) {
      clusterPollInFlight = true;
    } else {
      clusterResponse = null;
      clusterError = null;
      clusterLoading = true;
    }
    try {
      const response = await lucidApi.getClusterStatus();
      if (request === clusterRequest) {
        if (preserveDrafts && clusterResponse) {
          // Refresh live quorum without replacing the form's peer choices.
          clusterResponse = {
            ...clusterResponse,
            quorum: response.quorum,
            status: { ...clusterResponse.status, quorum: response.status.quorum },
          };
          return;
        }
        clusterResponse = response;
        if (preserveDrafts) return;
        const selected: Record<string, boolean> = {};
        for (const id of response.status.cluster_rpc_peers ?? []) {
          selected[id] = true;
        }
        clusterSelectedPeers = selected;
        peerLabelsDraft = {
          ...(overview?.status.peer_labels ?? {}),
          ...(response.status.peer_labels ?? {}),
        };
        clusterSplitDraft = response.status.cluster_tensor_split ?? "";
        const budgetBytes = [
          response.status.cluster_helper_budget_bytes,
          response.cluster_helper_budget_bytes,
          overview?.status.cluster_helper_budget_bytes,
        ].find((value) => value !== undefined) ?? null;
        if (!budgetBytes || budgetBytes <= 0) {
          clusterHelperBudgetPreset = "auto";
          clusterHelperBudgetCustomGb = "";
        } else {
          const gb = Math.round((budgetBytes / GIB_BYTES) * 10) / 10;
          if (HELPER_BUDGET_PRESETS_GB.includes(gb as (typeof HELPER_BUDGET_PRESETS_GB)[number])) {
            clusterHelperBudgetPreset = String(gb);
            clusterHelperBudgetCustomGb = "";
          } else {
            clusterHelperBudgetPreset = "custom";
            clusterHelperBudgetCustomGb = String(gb);
          }
        }
        const rawAutoSplit =
          response.status.cluster_auto_split ??
          response.cluster_auto_split ??
          overview?.status.cluster_auto_split;
        clusterAutoSplit =
          typeof rawAutoSplit === "boolean"
            ? rawAutoSplit
            : !(response.status.cluster_tensor_split && response.status.cluster_tensor_split.trim().length > 0);
      }
    } catch {
      if (!preserveDrafts && request === clusterRequest) {
        clusterError = "Cluster status could not be loaded.";
      }
    } finally {
      if (preserveDrafts) clusterPollInFlight = false;
      else if (request === clusterRequest) clusterLoading = false;
    }
  }

  async function handleToggleCluster() {
    const enabled = clusterStatus?.cluster_enabled;
    if (typeof enabled !== "boolean") return;
    try {
      busy = true;
      clusterError = null;
      const next = !enabled;
      await lucidApi.updateSettings({ cluster_enabled: next });
      await refresh();
      if (showClusterModal) await loadClusterStatus();
      showToast(next ? "Trusted-Circle cluster enabled" : "Trusted-Circle cluster disabled");
    } catch {
      if (showClusterModal) clusterError = "The cluster setting could not be changed.";
    } finally {
      busy = false;
    }
  }

  async function saveHelperBudgetBytes(bytes: number | null, label: string) {
    try {
      savingHelperBudget = true;
      clusterError = null;
      const status = await lucidApi.updateSettings({ cluster_helper_budget_bytes: bytes });
      if (overview) overview = { ...overview, status };
      if (showClusterModal) await loadClusterStatus();
      showToast(`Helper share budget set to ${label}`);
    } catch (err) {
      if (showClusterModal) {
        clusterError = err instanceof Error ? err.message : "Could not save helper memory budget.";
      }
    } finally {
      savingHelperBudget = false;
    }
  }

  async function handleHelperBudgetPresetChange(preset: string) {
    clusterHelperBudgetPreset = preset;
    if (preset === "custom") return;
    if (preset === "auto") {
      clusterHelperBudgetCustomGb = "";
      await saveHelperBudgetBytes(null, "Auto");
      return;
    }
    const gb = Number(preset);
    if (Number.isFinite(gb) && gb > 0 && gb <= MAX_HELPER_BUDGET_GB) {
      await saveHelperBudgetBytes(Math.round(gb * GIB_BYTES), `${gb} GB`);
    }
  }

  async function handleSaveCustomHelperBudget() {
    const gb = Number(clusterHelperBudgetCustomGb);
    if (!Number.isFinite(gb) || gb < 1 || gb > MAX_HELPER_BUDGET_GB) {
      clusterError = `Enter a helper budget between 1 GB and ${MAX_HELPER_BUDGET_GB} GB.`;
      return;
    }
    await saveHelperBudgetBytes(Math.round(gb * GIB_BYTES), `${gb} GB`);
  }

  async function handleToggleAutoSplit(enabled: boolean) {
    const prev = clusterAutoSplit;
    clusterAutoSplit = enabled;
    try {
      busy = true;
      clusterError = null;
      showToast("Updating cluster mode and restarting local engine…");
      const status = await lucidApi.updateSettings(
        enabled
          ? { cluster_auto_split: true, cluster_tensor_split: null }
          : { cluster_auto_split: false },
      );
      if (overview) overview = { ...overview, status };
      if (showClusterModal) await loadClusterStatus();
      showToast(enabled ? "Auto-Split (Slice Quorum) enabled" : "Manual tensor split mode enabled");
    } catch (err) {
      clusterAutoSplit = prev;
      if (showClusterModal) {
        clusterError = err instanceof Error ? err.message : "Could not update Auto-Split setting.";
      }
    } finally {
      busy = false;
    }
  }

  async function handleRebalanceCluster() {
    try {
      rebalancing = true;
      clusterError = null;
      await lucidApi.rebalanceCluster();
      if (showClusterModal) await loadClusterStatus();
      showToast("Cluster slices rebalanced");
    } catch (err) {
      if (showClusterModal) {
        clusterError = err instanceof Error ? err.message : "Could not rebalance cluster slices.";
      }
    } finally {
      rebalancing = false;
    }
  }

  async function handleSaveClusterHelpers() {
    try {
      busy = true;
      clusterError = null;
      const peers = clusterHelperCandidates
        .map((p) => p.peer_id)
        .filter((id) => Boolean(clusterSelectedPeers[id]));
      const split =
        !clusterAutoSplit && peers.length > 0 && clusterSplitDraft.trim().length > 0
          ? clusterSplitDraft.trim()
          : null;
      await lucidApi.updateSettings({
        cluster_enabled: peers.length > 0 ? true : (clusterStatus?.cluster_enabled ?? false),
        cluster_rpc_peers: peers,
        cluster_tensor_split: split,
        peer_labels: peerLabelsDraft,
      });
      await refresh();
      if (showClusterModal) await loadClusterStatus();
      showToast(
        peers.length > 0
          ? `Sliced cluster active with ${peers.length} helper${peers.length === 1 ? "" : "s"}`
          : "Returned to single-device mode"
      );
    } catch (err) {
      if (showClusterModal) {
        clusterError = err instanceof Error ? err.message : "Could not save GPU helper settings.";
      }
    } finally {
      busy = false;
    }
  }

  async function handleRestartService() {
    try {
      busy = true;
      errorBanner = null;
      overview = await lucidApi.restartDaemon();
      showToast("LUCID service restarted");
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function handlePullModel(model: ModelEntry) {
    try {
      busy = true;
      errorBanner = null;
      showToast(`Downloading verified weights for ${model.name}…`);
      await lucidApi.pullModel(model.name, model.cid);
      await refresh();
      showToast(`Downloaded & verified ${model.name}`);
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }
</script>

<div class="shell">
  <header class="topbar">
    <div class="brand">
      <span class="dot" class:green={overview?.status.state === "connected"} class:amber={Boolean(overview?.status.paused_reason)}></span>
      <span class="brand-name">LUCID</span>
      <span class="pill">
        {#if loading}
          Starting…
        {:else if overview}
          {statusPillText(
            overview.status.state,
            overview.status.peer_count,
            overview.status.paused_reason,
            overview.status.authorized_peer_count
          )}
        {:else}
          Offline
        {/if}
      </span>
      {#if overview?.status.tor_socks5_active}
        <span class="pill tor-pill" title={`Fail-closed Tor SOCKS5 via ${overview.status.tor_socks5_proxy ?? "127.0.0.1:9050"}`}>
          Tor SOCKS5 · Protected
        </span>
      {/if}
    </div>

    <div class="actions">
      <button class="ghost" onclick={handleOpenMonitor} disabled={!overview}>
        Monitor
      </button>
      <button class="ghost" onclick={handleOpenCluster} disabled={!overview}>
        Cluster
      </button>
      <button class="ghost" onclick={() => (showPeersModal = true)} disabled={!overview}>
        Peers{#if overview?.peers} ({overview.peers.length}){/if}
      </button>
      <button onclick={() => (showJoinModal = true)} disabled={!overview}>Join Invite</button>
      <button class="primary" onclick={handleCreateInvite} disabled={busy || !overview}>
        Share Invite
      </button>
      {#if updateCheck?.update_available}
        <button
          class="ghost"
          onclick={handleOpenSettings}
          title={`Update available: ${updateCheck.latest_tag}`}
        >
          Update
        </button>
      {/if}
      <button class="ghost icon-btn" onclick={handleOpenSettings} aria-label="Settings" title="Settings & Safety">
        <svg class="ui-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M9.594 3.94c.09-.542.56-.94 1.11-.94h2.593c.55 0 1.02.398 1.11.94l.213 1.281c.063.374.313.686.645.87.074.04.147.083.22.127.325.196.72.257 1.075.124l1.217-.456a1.125 1.125 0 0 1 1.37.49l1.296 2.247a1.125 1.125 0 0 1-.26 1.431l-1.003.827c-.293.241-.438.613-.43.992a7.723 7.723 0 0 1 0 .255c-.008.378.137.75.43.991l1.004.827c.424.35.534.955.26 1.43l-1.298 2.247a1.125 1.125 0 0 1-1.369.491l-1.217-.456c-.355-.133-.75-.072-1.076.124a6.47 6.47 0 0 1-.22.128c-.331.183-.581.495-.644.869l-.213 1.281c-.09.543-.56.94-1.11.94h-2.594c-.55 0-1.019-.398-1.11-.94l-.213-1.281c-.062-.374-.312-.686-.644-.87a6.52 6.52 0 0 1-.22-.127c-.325-.196-.72-.257-1.076-.124l-1.217.456a1.125 1.125 0 0 1-1.369-.49l-1.297-2.247a1.125 1.125 0 0 1 .26-1.431l1.004-.827c.292-.24.437-.613.43-.991a6.932 6.932 0 0 1 0-.255c.007-.38-.138-.751-.43-.992l-1.004-.827a1.125 1.125 0 0 1-.26-1.43l1.297-2.247a1.125 1.125 0 0 1 1.37-.491l1.216.456c.356.133.751.072 1.076-.124.072-.044.146-.086.22-.128.332-.183.582-.495.644-.869l.214-1.28Z" />
          <path d="M15 12a3 3 0 1 1-6 0 3 3 0 0 1 6 0Z" />
        </svg>
      </button>
    </div>
  </header>

  {#if errorBanner}
    <div class="banner error">
      <span>{errorBanner}</span>
      <button class="ghost" onclick={() => (errorBanner = null)}>Dismiss</button>
    </div>
  {/if}

  {#if toast}
    <div class="toast">{toast}</div>
  {/if}

  <div class="workspace">
    <aside class="sidebar">
      <div class="sidebar-controls">
        <input type="search" placeholder="Find a model…" bind:value={search} />
        <div class="segmented">
          <button class:active={filter === "all"} onclick={() => (filter = "all")}>All</button>
          <button class:active={filter === "local"} onclick={() => (filter = "local")}>
            On Device
          </button>
          <button class:active={filter === "sharing"} onclick={() => (filter = "sharing")}>
            Sharing
          </button>
        </div>
      </div>

      <div class="model-list">
        {#if filteredModels.length === 0}
          <div class="empty-list">
            <p class="empty-title">No models here yet</p>
            <p class="empty-sub">
              Add a local model folder or join a network invite to see available models.
            </p>
          </div>
        {:else}
          {#each filteredModels as model (model.id)}
            <button
              class="model-row"
              class:selected={selectedId === model.id}
              onclick={() => {
                selectedId = model.id;
                showDetails = false;
              }}
            >
              <div class="row-top">
                <span class="row-name">{model.name}</span>
                {#if model.providing && model.available_locally}
                  <span class="chip sharing">Providing</span>
                {:else if model.needs_restart}
                  <span class="chip">Restart to load</span>
                {:else if model.peer_count > 0}
                  <span class="chip">{model.peer_count} {model.peer_count === 1 ? "peer" : "peers"}</span>
                {/if}
              </div>
              <div class="row-meta">
                <span>{sourceLabel(model.source)}</span>
                {#if model.size_bytes > 0}
                  <span>· {formatBytes(model.size_bytes)}</span>
                {/if}
              </div>
            </button>
          {/each}
        {/if}
      </div>

      <div class="sidebar-footer">
        <button class="full-btn" onclick={handleAddFolder} disabled={busy}>
          + Add model folder
        </button>
      </div>
    </aside>

    <main class="detail">
      {#if selectedModel}
        <div class="detail-inner">
          <div class="detail-header">
            <div>
              <h1>{selectedModel.name}</h1>
              <p class="subtitle">
                {sourceLabel(selectedModel.source)}
                {#if selectedModel.size_bytes > 0}
                  · {formatBytes(selectedModel.size_bytes)}
                {/if}
                {#if selectedModel.quantization}
                  · {selectedModel.quantization}
                {/if}
                {#if selectedModel.peer_count > 0}
                  · {selectedModel.peer_count} {selectedModel.peer_count === 1 ? "peer" : "peers"} online
                {/if}
              </p>
            </div>
          </div>

          <section class="card">
            <div class="toggle-row">
              <div>
                <div class="row-label">Available for local apps</div>
                <div class="row-help">
                  Use this model in Open WebUI or any Ollama client on
                  <span class="mono">{overview?.status.api_address ?? "http://127.0.0.1:11435"}</span>
                </div>
              </div>
              <span class="badge" class:on={selectedModel.available_locally || selectedModel.can_request}>
                {#if selectedModel.available_locally || selectedModel.can_request}
                  Ready
                {:else if selectedModel.needs_restart}
                  Restart to load
                {:else}
                  Join or enable
                {/if}
              </span>
            </div>

            <div class="divider"></div>

            <div class="toggle-row">
              <div>
                <div class="row-label">Help provide to my network</div>
                <div class="row-help">
                  {#if selectedModel.needs_restart}
                    Approved to provide — restart the LUCID service to start the local inference worker
                  {:else if selectedModel.providing}
                    Sharing with your authorized network · auto-pauses on battery & high heat
                  {:else if !selectedModel.on_device}
                    Only models stored on this device can be provided right now
                  {:else if !selectedModel.fits_hardware}
                    Larger than recommended memory for this machine
                  {:else}
                    Off by default — LUCID always asks permission before sharing your hardware
                  {/if}
                </div>
              </div>
              <button
                class:primary={!selectedModel.providing}
                disabled={busy || !selectedModel.on_device}
                onclick={() => selectedModel && requestToggleProvide(selectedModel)}
              >
                {selectedModel.providing ? "Stop Providing" : "Provide…"}
              </button>
            </div>
          </section>

          <div class="cta-row">
            {#if selectedModel.can_request || selectedModel.available_locally}
              <button
                class="primary"
                onclick={() => {
                  chatInitialModel = selectedModel?.name ?? null;
                  showChatModal = true;
                }}
              >
                Chat
              </button>
              <button onclick={() => selectedModel && handleOpenChat(selectedModel)}>
                Open WebUI ↗
              </button>
            {:else if selectedModel.needs_restart}
              <button class="primary" disabled={busy} onclick={handleRestartService}>
                Restart Service to Load
              </button>
            {:else if !selectedModel.on_device}
              <button class="primary" onclick={() => (showJoinModal = true)}>
                Join Network to Use
              </button>
            {/if}
            {#if !selectedModel.on_device && selectedModel.peer_count > 0}
              <button
                disabled={busy}
                onclick={() => selectedModel && handlePullModel(selectedModel)}
              >
                Download Locally (P2P)
              </button>
            {/if}
            <button
              onclick={() =>
                copyText(overview?.status.api_address ?? "http://127.0.0.1:11435", "API address")}
            >
              Copy API Address
            </button>
          </div>

          <section class="card subtle">
            <button class="disclosure" onclick={() => (showDetails = !showDetails)}>
              <span>{showDetails ? "▾" : "▸"} Verification & device details</span>
            </button>
            {#if showDetails}
              <div class="details-grid">
                <div><strong>Execution:</strong> Whole-model serving with signed receipts</div>
                {#if selectedModel.cid}
                  <div><strong>Model fingerprint:</strong> <span class="mono">{selectedModel.cid.slice(0, 16)}…</span></div>
                {/if}
                {#if overview?.probe}
                  <div><strong>This device:</strong> {overview.probe.hardware.summary}</div>
                  <div><strong>Inference engine:</strong> {overview.probe.runtime.status}</div>
                {/if}
              </div>
            {/if}
          </section>

          <p class="privacy-note">
            Remote contributors can read prompts they process. Everything runs inside a private sandbox on loopback only — never exposed to the public internet.
          </p>
        </div>
      {:else}
        <div class="welcome-empty">
          <h1>Your models. Your network.</h1>
          <p class="subtitle">
            Connect an invite link to use models from your network, or add a local model folder to choose what this machine helps provide.
          </p>
          <div class="cta-row">
            <button class="primary" onclick={() => (showJoinModal = true)}>Join with Invite</button>
            <button onclick={handleAddFolder}>+ Add Model Folder</button>
          </div>
          {#if overview?.probe}
            <div class="probe-chip">
              {overview.probe.hardware.summary}
            </div>
          {/if}
        </div>
      {/if}
    </main>
  </div>
</div>

<!-- Consumer-First 2-Question Onboarding / Memory & Disk Comfort Sheet -->
{#if (showOnboarding || showAdjustOnboarding) && overview?.probe}
  <OnboardingSheet
    hardware={overview.probe.hardware}
    status={overview.status}
    {busy}
    adjustMode={showAdjustOnboarding && overview.status.onboarding_completed}
    onComplete={handleCompleteOnboarding}
    onCancel={() => (showAdjustOnboarding = false)}
  />
{/if}

<!-- Permission Confirmation Before Providing a Model -->
{#if pendingProvideModel}
  <div class="backdrop">
    <div class="modal">
      <h2>Permission to provide {pendingProvideModel.name}?</h2>
      <p class="subtitle">
        Only people you explicitly invite will be able to send inference requests to this machine. LUCID automatically pauses when on battery or above 75 °C.
      </p>
      {#if overview?.probe && overview.probe.runtime.status !== "ready"}
        <div class="card compact">
          {#if overview.probe.runtime.status === "detected_unpinned"}
            LUCID will verify and pin your existing <span class="mono">llama-server</span> by SHA-256.
          {:else}
            LUCID will download the official SHA-256-verified <span class="mono">llama-server</span>
            ({overview.probe.runtime.downloadable_backend}, {formatBytes(overview.probe.runtime.downloadable_size_bytes ?? 0)})
            into your private app sandbox.
          {/if}
        </div>
      {/if}
      <div class="modal-actions">
        <button onclick={() => (pendingProvideModel = null)} disabled={busy}>Cancel</button>
        <button
          class="primary"
          onclick={() => pendingProvideModel && applyProvide(pendingProvideModel, true)}
          disabled={busy}
        >
          {runtimeBusy ? "Installing & verifying engine…" : "Allow & Start Providing"}
        </button>
      </div>
    </div>
  </div>
{/if}

<!-- Join Invite Modal -->
{#if showJoinModal}
  <div class="backdrop">
    <div class="modal">
      <h2>Join a Network</h2>
      <p class="subtitle">
        Paste a <span class="mono">lucid://join/…</span> invitation link from someone you trust. Your private key never leaves this device.
      </p>
      <input
        type="password"
        placeholder="Paste lucid://join/… invitation"
        bind:value={joinInput}
        onkeydown={(e) => e.key === "Enter" && handleJoinInvite()}
      />
      <div class="modal-actions">
        <button onclick={() => (showJoinModal = false)}>Cancel</button>
        <button class="primary" onclick={handleJoinInvite} disabled={busy || !joinInput.trim()}>
          Join Network
        </button>
      </div>
    </div>
  </div>
{/if}

<!-- Share Invite Modal -->
{#if showInviteModal && activeInvite}
  <div class="backdrop">
    <div class="modal">
      <h2>Share Network Invite</h2>
      <p class="subtitle">
        Send this one-time link to a device you trust. Clicking it opens LUCID directly. Valid for 30 minutes.
      </p>
      <div class="invite-box mono selectable">{activeInvite.invitation}</div>
      <div class="modal-actions">
        <button onclick={() => (showInviteModal = false)}>Done</button>
        <button
          class="primary"
          onclick={() => activeInvite && copyText(activeInvite.invitation, "invite link")}
        >
          Copy Invite Link
        </button>
      </div>
    </div>
  </div>
{/if}

{#snippet connectionList(peers: PeerEntry[] | null | undefined)}
  {#if !peers}
    <p class="row-help">Connection details unavailable.</p>
  {:else if peers.length === 0}
    <p class="row-help">No connected peers reported.</p>
  {:else}
    {@const orderedPeers = [...peers].sort(
      (a, b) => Number(b.authorized === true) - Number(a.authorized === true),
    )}
    <ul class="peer-list connection-list">
      {#each orderedPeers as peer (peer.peer_id)}
        <li class="peer-row">
          <span class="mono">{shortPeerId(peer.peer_id)}</span>
          <span class="peer-badges">
            <span class="chip" class:sharing={peer.authorized === true}>
              {#if peer.authorized === true}
                Circle authorized
              {:else if peer.authorized === false}
                Other connection
              {:else}
                Authorization unknown
              {/if}
            </span>
            <span class="chip">{connectionPathLabel(peer.path)}</span>
          </span>
        </li>
      {/each}
    </ul>
  {/if}
{/snippet}

<!-- Peers Modal -->
{#if showPeersModal && overview}
  <div class="backdrop">
    <div class="modal peers-modal" role="dialog" aria-modal="true" aria-labelledby="peers-title">
      <h2 id="peers-title">Peers</h2>
      <section class="card compact">
        <h3 class="row-label">Network enrollment</h3>
        <p class="row-help">{deviceEnrollment}.</p>
      </section>
      <section class="connection-section">
        <h3 class="row-label">
          Network connections{#if overview.peers} ({overview.peers.length}){/if}
        </h3>
        <p class="row-help">Active network path · {connectionPathLabel(overview.status.active_path)}</p>
        {@render connectionList(overview.peers)}
      </section>
      <div class="modal-actions">
        <button class="primary" onclick={() => (showPeersModal = false)}>Close</button>
      </div>
    </div>
  </div>
{/if}

<!-- Trusted-Circle Cluster Modal -->
{#if showClusterModal}
  <div class="backdrop">
    <div class="modal wide cluster-modal" role="dialog" aria-modal="true" aria-labelledby="cluster-title">
      <h2 id="cluster-title">Trusted-Circle Cluster</h2>
      <p class="subtitle">
        Tier 1 shares model activations with enrolled circle devices so they can run a model together.
        Everyone operating those devices must be fully trusted with the activations. Per llama.cpp's
        RPC security model, granting a peer access to your RPC bridge carries full machine-level trust
        comparable to SSH access—only enroll devices and operators you completely trust. Open-network
        sharding is disabled.
      </p>

      {#if clusterError}
        <p class="row-help" role="alert">{clusterError}</p>
      {/if}

      {#if clusterLoading}
        <p class="row-help" role="status">Loading cluster status…</p>
      {:else if clusterStatus}
        <section class="card compact">
          <div class="toggle-row">
            <div>
              <h3 class="row-label">Participate in Tier 1</h3>
              <p class="row-help">
                {#if clusterStatus.cluster_enabled === true}Enabled.{:else if clusterStatus.cluster_enabled === false}Disabled.{/if}
                {deviceEnrollment}.
              </p>
            </div>
            {#if typeof clusterStatus.cluster_enabled === "boolean"}
              <button
                class:primary={!clusterStatus.cluster_enabled}
                disabled={busy}
                onclick={handleToggleCluster}
              >
                {clusterStatus.cluster_enabled ? "Disable" : "Enable"}
              </button>
            {:else}
              <span class="chip">Setting unavailable</span>
            {/if}
          </div>

          {#if clusterStatus.trust_label === "trusted-circle-sharded" || clusterResponse?.response_trust_label || clusterStatus.active_rpc_offload}
            <div class="cluster-labels">
              {#if clusterStatus.active_rpc_offload}
                <span>Worker offload <span class="chip sharing">Active ({clusterStatus.cluster_rpc_peers?.length ?? 0} helper{(clusterStatus.cluster_rpc_peers?.length ?? 0) === 1 ? "" : "s"})</span></span>
              {/if}
              {#if clusterStatus.trust_label === "trusted-circle-sharded"}
                <span>Cluster mode <span class="chip">{clusterStatus.trust_label}</span></span>
              {/if}
              {#if clusterResponse?.response_trust_label}
                <span>API response <span class="chip">{clusterResponse.response_trust_label}</span></span>
              {/if}
            </div>
          {/if}
        </section>

        {#if clusterQuorum.length > 0}
          <section class="card compact quorum-section" aria-labelledby="cluster-quorum-title">
            <div class="toggle-row">
              <div>
                <h3 class="row-label" id="cluster-quorum-title">Slice Quorum</h3>
                <p class="row-help">
                  Live slice allocation across this device and online helpers.
                </p>
              </div>
              <button
                class="compact-btn"
                disabled={busy || rebalancing}
                onclick={handleRebalanceCluster}
              >
                {rebalancing ? "Rebalancing…" : "Rebalance"}
              </button>
            </div>

            <div class="quorum-list">
              {#each clusterQuorum as item (item.model_cid || item.model)}
                {@const pct = quorumProgressPct(item)}
                <div class="quorum-item">
                  <div class="quorum-head">
                    <span class="quorum-model">{item.model}</span>
                    <span
                      class="quorum-badge"
                      class:ready={item.state === "ready"}
                      class:waiting={item.state === "waiting"}
                      class:loading={item.state === "loading"}
                      class:blocked={item.state === "blocked"}
                    >
                      {quorumBadgeText(item)}
                    </span>
                  </div>

                  <div
                    class="quorum-progress"
                    role="progressbar"
                    aria-valuenow={item.online_slices}
                    aria-valuemin={0}
                    aria-valuemax={Math.max(1, item.required_slices)}
                    aria-label={`${item.model} slice quorum`}
                  >
                    <div
                      class="quorum-progress-fill"
                      class:ready={item.state === "ready"}
                      class:waiting={item.state === "waiting"}
                      class:loading={item.state === "loading"}
                      class:blocked={item.state === "blocked"}
                      style={`width: ${pct}%;`}
                    ></div>
                  </div>

                  <div class="quorum-meta">
                    <span>{formatSliceSize(item.slice_bytes)}</span>
                    {#if item.ctx_size > 0}
                      <span>· {Math.round(item.ctx_size / 1024)}K ctx</span>
                    {/if}
                    <span>· This Device: {formatSliceCount(item.local_slices)}</span>
                  </div>

                  {#if item.helpers.length > 0}
                    <div class="quorum-helpers">
                      {#each item.helpers as helper (helper.label)}
                        <span
                          class="chip"
                          class:sharing={helper.status === "online"}
                          class:warn={helper.status === "stale" || helper.status === "update_required"}
                          class:danger={helper.status === "refused"}
                        >
                          {helper.label} · {formatSliceCount(helper.slices)}{helper.backend == null ? "" : ` · ${helper.backend.toUpperCase()}`}{helperStatusTag(helper.status)}
                        </span>
                      {/each}
                    </div>
                  {/if}

                  {#if item.reason && item.state !== "blocked"}
                    <p class="row-help">{item.reason}</p>
                  {/if}
                </div>
              {/each}
            </div>
          </section>
        {/if}

        <section class="card compact" aria-labelledby="cluster-slice-controls-title">
          <h3 class="row-label" id="cluster-slice-controls-title">Slice Quorum &amp; Helper Budget</h3>

          <div class="toggle-row">
            <div>
              <div class="row-label">Auto-Split (Slice Quorum)</div>
              <p class="row-help">
                Automatically distributes discrete slices across this device and online helpers.
              </p>
            </div>
            <div class="cluster-inline-actions">
              <button
                class="compact-btn"
                disabled={busy || rebalancing}
                onclick={handleRebalanceCluster}
                title="Recompute discrete slice placement across online helpers"
              >
                {rebalancing ? "Rebalancing…" : "Rebalance"}
              </button>
              <button
                class:primary={clusterAutoSplit}
                disabled={busy}
                onclick={() => handleToggleAutoSplit(!clusterAutoSplit)}
              >
                {clusterAutoSplit ? "On" : "Off"}
              </button>
            </div>
          </div>

          <div class="divider compact-divider"></div>

          <div class="toggle-row helper-budget-row">
            <div>
              <label class="row-label" for="helper-budget-select">Share up to X GB as helper</label>
              <p class="row-help">
                Caps how much GPU/unified memory this device offers when assisting trusted peers.
              </p>
            </div>
            <div class="helper-budget-controls">
              <select
                id="helper-budget-select"
                class="compact-select"
                value={clusterHelperBudgetPreset}
                disabled={savingHelperBudget || busy}
                onchange={(e) => handleHelperBudgetPresetChange(e.currentTarget.value)}
              >
                <option value="auto">Auto</option>
                {#each HELPER_BUDGET_PRESETS_GB as gb (gb)}
                  <option value={String(gb)}>{gb} GB</option>
                {/each}
                <option value="custom">Custom (GB)…</option>
              </select>
            </div>
          </div>

          {#if clusterHelperBudgetPreset === "custom"}
            <div class="inline-field">
              <input
                type="number"
                min="1"
                max={MAX_HELPER_BUDGET_GB}
                step="1"
                placeholder="Memory cap in GB (1–1024)"
                bind:value={clusterHelperBudgetCustomGb}
                disabled={savingHelperBudget || busy}
              />
              <button
                class="primary"
                disabled={savingHelperBudget || busy || !clusterHelperBudgetCustomGb}
                onclick={handleSaveCustomHelperBudget}
              >
                {savingHelperBudget ? "Saving…" : "Save"}
              </button>
            </div>
          {/if}
        </section>

        <section class="card compact" aria-labelledby="cluster-helpers-title">
          <h3 class="row-label" id="cluster-helpers-title">GPU helpers for sliced chat</h3>
          <p class="row-help">
            Select authorized circle devices to split one model across multiple GPUs over
            encrypted peer tunnels. Helpers must also have Tier 1 enabled.
          </p>
          {#if clusterHelperCandidates.length === 0}
            <p class="row-help">
              No authorized circle devices connected yet. Use Join Invite or Share Invite to pair
              your other machines first.
            </p>
          {:else}
            <ul class="peer-list connection-list">
              {#each clusterHelperCandidates as peer (peer.peer_id)}
                <li class="peer-row">
                  <label class="toggle-row" style="gap: 8px; cursor: pointer; flex: 1;">
                    <input
                      type="checkbox"
                      checked={Boolean(clusterSelectedPeers[peer.peer_id])}
                      onchange={(e) => {
                        clusterSelectedPeers = {
                          ...clusterSelectedPeers,
                          [peer.peer_id]: e.currentTarget.checked,
                        };
                      }}
                      disabled={busy}
                    />
                    <input
                      type="text"
                      class="device-label-input"
                      placeholder={`Name device (${shortPeerId(peer.peer_id)})`}
                      value={peerLabelsDraft[peer.peer_id] ?? ""}
                      oninput={(e) => {
                        peerLabelsDraft = {
                          ...peerLabelsDraft,
                          [peer.peer_id]: e.currentTarget.value,
                        };
                      }}
                      disabled={busy}
                      aria-label="Friendly device name"
                    />
                  </label>
                  <span class="peer-badges">
                    <span class="chip sharing">Circle authorized</span>
                    {#if peer.path}
                      <span class="chip">{connectionPathLabel(peer.path)}</span>
                    {:else}
                      <span class="chip">Saved</span>
                    {/if}
                  </span>
                </li>
              {/each}
            </ul>
            <div class="field-row" style="margin-top: 10px;">
              <label class="row-help" for="cluster-split-input">
                {#if clusterAutoSplit}
                  Manual tensor split override (turn off Auto-Split above to edit)
                {:else}
                  Manual tensor split override (overrides Auto-Split — helpers in order, then this device, e.g. 10,10,80)
                {/if}
              </label>
              <input
                id="cluster-split-input"
                type="text"
                placeholder={clusterAutoSplit ? "Managed by Auto-Split (Slice Quorum)" : "Auto (or e.g. 10,10,80)"}
                bind:value={clusterSplitDraft}
                disabled={busy || clusterAutoSplit}
              />
            </div>
            <div style="margin-top: 10px; display: flex; justify-content: flex-end;">
              <button class="primary" disabled={busy} onclick={handleSaveClusterHelpers}>
                Save Helpers &amp; Restart Service
              </button>
            </div>
          {/if}
        </section>

        <section class="card compact" aria-labelledby="cluster-memory-title">
          <h3 class="row-label" id="cluster-memory-title">Available memory</h3>
          <dl class="cluster-memory">
            <div>
              <dt>This device · reported capacity</dt>
              <dd>
                {clusterMemory === "—" ? "Unavailable" : clusterMemory}
                {#if clusterMemory !== "—" && clusterStatus.local_node?.backend}
                  <span class="chip">{clusterStatus.local_node.backend}</span>
                {/if}
              </dd>
            </div>
            <div>
              <dt>Pool across eligible devices</dt>
              <dd>Unavailable</dd>
            </div>
          </dl>
          <p class="row-help" id="cluster-preview-unavailable">
            Pooled memory and layer split preview need per-device capacity, which this daemon
            does not report.
          </p>
        </section>

        <section class="connection-section">
          <h3 class="row-label">Network connections</h3>
          {@render connectionList(clusterStatus.connected_peers)}
        </section>
      {/if}

      <div class="modal-actions">
        {#if clusterStatus}
          <button disabled aria-describedby="cluster-preview-unavailable">Preview Layer Split</button>
        {:else if !clusterLoading}
          <button onclick={() => loadClusterStatus()}>Retry</button>
        {/if}
        <button class="primary" onclick={handleCloseCluster}>Done</button>
      </div>
    </div>
  </div>
{/if}

<!-- Built-in chat modal -->
{#if showChatModal}
  <div class="backdrop">
    <div class="modal wide chat-modal" role="dialog" aria-modal="true" aria-labelledby="lucid-chat-title">
      <ChatPanel models={chatModels} initialModel={chatInitialModel} onCopy={copyText} />
      <div class="modal-actions">
        <button onclick={() => (showChatModal = false)}>Close</button>
      </div>
    </div>
  </div>
{/if}

<!-- Settings & Safety Modal -->
{#if showSettingsModal && overview}
  <div class="backdrop">
    <div class="modal wide">
      <h2>Settings & Safety</h2>

      <div class="card compact">
        <div class="toggle-row">
          <div>
            <div class="row-label">Pause all providing</div>
            <div class="row-help">Immediately refuse remote requests while keeping local chat working</div>
          </div>
          <button
            onclick={() =>
              handleTogglePolicy(
                { manual_pause: !overview?.status.policy.manual_pause },
                overview?.status.policy.manual_pause ? "Providing resumed" : "Providing paused"
              )}
          >
            {overview.status.policy.manual_pause ? "Resume" : "Pause"}
          </button>
        </div>

        <div class="divider"></div>

        <div class="toggle-row">
          <div>
            <div class="row-label">Auto-pause on battery</div>
            <div class="row-help">Protects laptop battery life automatically</div>
          </div>
          <button
            onclick={() =>
              handleTogglePolicy(
                { auto_pause_on_battery: !overview?.status.policy.auto_pause_on_battery },
                "Updated battery protection"
              )}
          >
            {overview.status.policy.auto_pause_on_battery ? "On" : "Off"}
          </button>
        </div>
      </div>

      <div class="card compact">
        <div class="toggle-row">
          <div>
            <div class="row-label">Appearance</div>
            <div class="row-help">Choose Light, Dark, or match your system appearance</div>
          </div>
          <div class="theme-segmented" role="radiogroup" aria-label="Appearance">
            {#each (["system", "light", "dark"] as const) as option (option)}
              <button
                type="button"
                class="theme-seg-btn"
                class:active={themePref === option}
                role="radio"
                aria-checked={themePref === option}
                disabled={savingTheme}
                onclick={() => handleThemeChange(option)}
              >
                {option === "system" ? "System" : option === "light" ? "Light" : "Dark"}
              </button>
            {/each}
          </div>
        </div>
      </div>

      <div class="card compact">
        <div class="toggle-row">
          <div>
            <div class="row-label">Memory &amp; Disk Comfort Limits</div>
            <div class="row-help">
              Adjust how much memory and disk space LUCID is allowed to use on this device.
            </div>
          </div>
          <button
            onclick={() => {
              showSettingsModal = false;
              showAdjustOnboarding = true;
            }}
          >
            Adjust Sliders…
          </button>
        </div>
      </div>

      <div class="field context-window">
        <label for="context-window">Context Window</label>
        <select
          id="context-window"
          value={pendingContextSize ?? overview.status.llama_ctx_size}
          disabled={pendingContextSize !== null || pendingKvCacheQ8 !== null}
          aria-describedby="context-window-help"
          onchange={(event) => handleContextSizeChange(Number(event.currentTarget.value))}
        >
          <option value={8192}>8K (Default)</option>
          <option value={16384}>16K</option>
          <option value={32768}>32K (Coding)</option>
          <option value={65536}>64K</option>
          <option value={131072}>128K (High VRAM)</option>
          <option value={262144}>256K (Max VRAM)</option>
        </select>
        <div class="row-help" id="context-window-help" aria-live="polite">
          {pendingContextSize === null ? "Changing the context window restarts the local engine." : "Restarting the local engine…"}
          {#if (pendingContextSize ?? overview.status.llama_ctx_size) >= 131072}
            <div class="context-vram-warning">FP16 KV cache at 128K–256K uses ~16–64+ GiB extra RAM/VRAM and may OOM smaller cluster helpers.</div>
          {/if}
        </div>
        {#if contextSizeError}<div class="row-help" role="alert">{contextSizeError}</div>{/if}
      </div>

      <div class="field kv-cache-field">
        <label class="kv-toggle-label" for="kv-cache-q8">
          <input
            id="kv-cache-q8"
            type="checkbox"
            checked={pendingKvCacheQ8 ?? Boolean(overview.status.llama_kv_cache_q8)}
            disabled={pendingKvCacheQ8 !== null || pendingContextSize !== null}
            aria-describedby="kv-cache-q8-help"
            onchange={(event) => handleKvCacheQ8Change(event.currentTarget.checked)}
          />
          <span>Quantized KV Cache (<span class="mono">q8_0</span>)</span>
        </label>
        <div class="row-help" id="kv-cache-q8-help" aria-live="polite">
          {pendingKvCacheQ8 === null
            ? "Roughly doubles how much context fits per slice with minor precision trade-off (restarts local engine)."
            : "Restarting the local engine…"}
        </div>
        {#if kvCacheQ8Error}<div class="row-help" role="alert">{kvCacheQ8Error}</div>{/if}
      </div>

      <div class="field">
        <label for="chat-url">Chat App URL (Open WebUI)</label>
        <div class="inline-field">
          <input id="chat-url" type="text" bind:value={chatUrlDraft} />
          <button
            onclick={() =>
              handleTogglePolicy({ chat_app_url: chatUrlDraft }, "Saved chat app URL")}
          >
            Save
          </button>
        </div>
      </div>

      <div class="card compact">
        <div class="toggle-row">
          <div>
            <div class="row-label">Software Updates (SHA-256 Verified)</div>
            <div class="row-help">
              {#if overview.status.tor_socks5_active}
                Disabled in Tor SOCKS5 mode to prevent clearnet GitHub requests
              {:else if updateCheck}
                Current {formatVersionLabel(updateCheck.current_version)} · Latest {updateCheck.latest_tag}
                {#if updateCheck.prerelease} (prerelease){/if}
              {:else}
                Checks GitHub Releases and verifies SHA-256 + OS signature before installing
              {/if}
            </div>
          </div>
          {#if !overview.status.tor_socks5_active}
            <div class="actions">
              <button
                class="ghost"
                onclick={() => handleCheckForUpdate(false)}
                disabled={checkingUpdate || installingUpdate}
              >
                {checkingUpdate ? "Checking…" : "Check Now"}
              </button>
              {#if updateCheck?.update_available && updateCheck.asset_name}
                <button
                  class="primary"
                  onclick={handleInstallUpdate}
                  disabled={installingUpdate}
                >
                  {installingUpdate
                    ? "Verifying…"
                    : updateCheck.can_auto_install
                      ? `Install ${updateCheck.latest_tag}`
                      : `Download ${updateCheck.latest_tag}`}
                </button>
              {/if}
            </div>
          {/if}
        </div>
        {#if updateNotice}
          <div class="row-help mono">{updateNotice}</div>
        {/if}
      </div>

      {#if overview.model_dirs.length > 0}
        <div class="field">
          <div class="section-title">Approved model folders</div>
          {#each overview.model_dirs as dir (dir)}
            <div class="peer-row">
              <span class="mono">{dir}</span>
              <button class="ghost" onclick={() => handleRemoveFolder(dir)}>Remove</button>
            </div>
          {/each}
        </div>
      {/if}

      <div class="modal-actions">
        <button class="primary" onclick={() => (showSettingsModal = false)}>Done</button>
      </div>
    </div>
  </div>
{/if}

<style>
  .shell {
    display: flex;
    flex-direction: column;
    height: 100%;
  }

  .topbar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 12px 18px;
    border-bottom: 1px solid var(--border);
    background: var(--bg-elevated);
  }

  .brand {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .brand-name {
    font-weight: 700;
    letter-spacing: 0.04em;
    font-size: 13px;
  }

  .dot {
    width: 9px;
    height: 9px;
    border-radius: 50%;
    background: var(--text-secondary);
  }

  .dot.green {
    background: var(--green);
  }

  .dot.amber {
    background: var(--amber);
  }

  .pill {
    font-size: 12px;
    color: var(--text-secondary);
    padding: 3px 9px;
    border-radius: 999px;
    background: var(--bg-subtle);
  }

  .tor-pill {
    color: #e9d5ff;
    background: rgba(147, 51, 234, 0.24);
    border: 1px solid rgba(192, 132, 252, 0.42);
    font-weight: 600;
  }

  .actions {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .banner {
    display: flex;
    align-items: center;
    justify-content: space-between;
    padding: 10px 18px;
    font-size: 13px;
  }

  .banner.error {
    background: rgba(220, 38, 38, 0.12);
    color: var(--red);
    border-bottom: 1px solid rgba(220, 38, 38, 0.25);
  }

  .toast {
    position: fixed;
    bottom: 20px;
    right: 20px;
    background: var(--text);
    color: var(--bg);
    padding: 9px 14px;
    border-radius: 999px;
    font-size: 13px;
    font-weight: 500;
    box-shadow: var(--shadow);
    z-index: 60;
  }

  .workspace {
    display: grid;
    grid-template-columns: 290px 1fr;
    flex: 1;
    min-height: 0;
  }

  .sidebar {
    display: flex;
    flex-direction: column;
    border-right: 1px solid var(--border);
    background: var(--bg-sidebar);
    min-height: 0;
  }

  .sidebar-controls {
    padding: 12px;
    display: flex;
    flex-direction: column;
    gap: 8px;
    border-bottom: 1px solid var(--border);
  }

  .segmented {
    display: grid;
    grid-template-columns: repeat(3, 1fr);
    background: var(--bg-subtle);
    padding: 3px;
    border-radius: var(--radius-sm);
    gap: 2px;
  }

  .segmented button {
    border: none;
    background: transparent;
    padding: 5px 6px;
    font-size: 12px;
    border-radius: 7px;
  }

  .segmented button.active {
    background: var(--bg-elevated);
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.08);
  }

  .model-list {
    flex: 1;
    overflow-y: auto;
    padding: 8px;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .model-row {
    text-align: left;
    border: 1px solid transparent;
    background: transparent;
    padding: 10px 11px;
    border-radius: 10px;
    display: flex;
    flex-direction: column;
    gap: 3px;
  }

  .model-row.selected {
    background: var(--bg-elevated);
    border-color: var(--border);
    box-shadow: 0 1px 4px rgba(0, 0, 0, 0.05);
  }

  .row-top {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px;
  }

  .row-name {
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .row-meta {
    font-size: 12px;
    color: var(--text-secondary);
    display: flex;
    gap: 5px;
  }

  .chip {
    font-size: 11px;
    padding: 2px 7px;
    border-radius: 999px;
    background: var(--bg-subtle);
    color: var(--text-secondary);
    flex-shrink: 0;
  }

  .chip.sharing {
    background: rgba(40, 167, 69, 0.16);
    color: var(--green);
  }

  .sidebar-footer {
    padding: 10px 12px;
    border-top: 1px solid var(--border);
  }

  .full-btn {
    width: 100%;
  }

  .empty-list {
    padding: 28px 14px;
    text-align: center;
    color: var(--text-secondary);
  }

  .empty-title {
    margin: 0 0 6px;
    font-weight: 600;
    color: var(--text);
  }

  .empty-sub {
    margin: 0;
    font-size: 12px;
  }

  .detail {
    overflow-y: auto;
    padding: 28px 34px;
  }

  .detail-inner {
    max-width: 680px;
    display: flex;
    flex-direction: column;
    gap: 18px;
  }

  h1 {
    margin: 0;
    font-size: 26px;
    letter-spacing: -0.02em;
  }

  h2 {
    margin: 0 0 8px;
    font-size: 19px;
  }

  .subtitle {
    margin: 4px 0 0;
    color: var(--text-secondary);
  }

  .card {
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: var(--radius);
    padding: 16px 18px;
    box-shadow: var(--shadow);
  }

  .card.compact {
    padding: 12px 14px;
    display: flex;
    flex-direction: column;
    gap: 6px;
    font-size: 13px;
    box-shadow: none;
  }

  .card.subtle {
    box-shadow: none;
    background: var(--bg-subtle);
  }

  .toggle-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
  }

  .row-label {
    font-weight: 600;
  }

  .row-help {
    font-size: 12.5px;
    color: var(--text-secondary);
    margin-top: 2px;
  }

  .divider {
    height: 1px;
    background: var(--border);
    margin: 14px 0;
  }

  .badge {
    font-size: 12px;
    font-weight: 600;
    padding: 4px 10px;
    border-radius: 999px;
    background: var(--bg-subtle);
    color: var(--text-secondary);
  }

  .badge.on {
    background: rgba(40, 167, 69, 0.16);
    color: var(--green);
  }

  .cta-row {
    display: flex;
    gap: 10px;
    flex-wrap: wrap;
  }

  .disclosure {
    background: transparent;
    border: none;
    padding: 0;
    font-size: 13px;
    color: var(--text-secondary);
  }

  .details-grid {
    margin-top: 10px;
    display: flex;
    flex-direction: column;
    gap: 5px;
    font-size: 12.5px;
    color: var(--text-secondary);
  }

  .privacy-note {
    margin: 4px 0 0;
    font-size: 12px;
    color: var(--text-secondary);
  }

  .welcome-empty {
    max-width: 520px;
    margin: 60px auto;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  .probe-chip {
    display: inline-block;
    align-self: flex-start;
    font-size: 12px;
    color: var(--text-secondary);
    background: var(--bg-subtle);
    padding: 6px 12px;
    border-radius: 999px;
  }

  .backdrop {
    position: fixed;
    inset: 0;
    background: rgba(0, 0, 0, 0.45);
    backdrop-filter: blur(6px);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 20px;
    z-index: 40;
  }

  .modal {
    width: 100%;
    max-width: 460px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: 16px;
    padding: 22px 24px;
    box-shadow: 0 18px 48px rgba(0, 0, 0, 0.25);
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  .modal.wide {
    max-width: 560px;
  }

  .chat-modal {
    height: min(680px, 100%);
    min-height: 0;
  }

  .cluster-modal,
  .peers-modal {
    max-height: 100%;
    overflow-y: auto;
  }

  .cluster-modal h3,
  .peers-modal h3,
  .cluster-modal .row-help,
  .peers-modal .row-help {
    margin: 0;
  }

  .connection-section,
  .cluster-labels,
  .cluster-memory {
    display: grid;
    gap: 8px;
  }

  .cluster-labels,
  .cluster-memory dt {
    color: var(--text-secondary);
    font-size: 12.5px;
  }

  .cluster-labels {
    grid-template-columns: repeat(auto-fit, minmax(200px, 1fr));
  }

  .cluster-labels > span,
  .cluster-memory > div {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    flex-wrap: wrap;
    gap: 6px 12px;
  }

  .cluster-memory,
  .cluster-memory dd,
  .connection-list {
    margin: 0;
  }

  .cluster-memory dd {
    font-weight: 600;
  }

  .connection-list {
    list-style: none;
    padding: 0;
  }

  .peer-badges {
    display: flex;
    flex-wrap: wrap;
    justify-content: flex-end;
    gap: 6px;
  }

  .modal-actions {
    display: flex;
    justify-content: flex-end;
    gap: 10px;
    margin-top: 4px;
  }

  .section-title {
    font-size: 13px;
    font-weight: 600;
  }

  .invite-box {
    background: var(--bg-subtle);
    padding: 10px 12px;
    border-radius: 9px;
    font-size: 12px;
    word-break: break-all;
    max-height: 110px;
    overflow-y: auto;
  }

  .peer-list {
    display: flex;
    flex-direction: column;
    gap: 8px;
    max-height: 240px;
    overflow-y: auto;
  }

  .peer-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding: 8px 10px;
    border-radius: 9px;
    background: var(--bg-subtle);
    font-size: 12.5px;
  }

  .field {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .field label {
    font-size: 12.5px;
    font-weight: 600;
  }

  .context-window select,
  .compact-select {
    align-self: flex-start;
    padding: 6px 10px;
    border: 1px solid var(--border);
    border-radius: 8px;
    background: var(--bg-elevated);
    color: inherit;
    font: inherit;
  }

  .context-vram-warning {
    color: var(--amber);
    margin-top: 4px;
  }

  .kv-toggle-label {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    cursor: pointer;
    align-self: flex-start;
  }

  .quorum-list {
    display: flex;
    flex-direction: column;
    gap: 10px;
    margin-top: 4px;
  }

  .quorum-item {
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding: 10px 11px;
    border-radius: 10px;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
  }

  .quorum-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
  }

  .quorum-model {
    font-weight: 600;
    font-size: 13px;
  }

  .quorum-badge {
    font-size: 11.5px;
    font-weight: 600;
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--bg-elevated);
    color: var(--text-secondary);
  }

  .quorum-badge.ready {
    background: rgba(40, 167, 69, 0.16);
    color: var(--green);
  }

  .quorum-badge.waiting {
    background: rgba(217, 119, 6, 0.16);
    color: var(--amber);
  }

  .quorum-badge.loading {
    background: rgba(0, 113, 227, 0.16);
    color: var(--accent);
  }

  .quorum-badge.blocked {
    background: rgba(220, 38, 38, 0.14);
    color: var(--red);
  }

  .quorum-progress {
    height: 6px;
    border-radius: 999px;
    background: var(--bg-elevated);
    overflow: hidden;
  }

  .quorum-progress-fill {
    height: 100%;
    border-radius: 999px;
    background: var(--text-secondary);
    transition: width 180ms ease;
  }

  .quorum-progress-fill.ready {
    background: var(--green);
  }

  .quorum-progress-fill.waiting {
    background: var(--amber);
  }

  .quorum-progress-fill.loading {
    background: var(--accent);
  }

  .quorum-progress-fill.blocked {
    background: var(--red);
  }

  .quorum-meta {
    display: flex;
    flex-wrap: wrap;
    gap: 5px;
    font-size: 12px;
    color: var(--text-secondary);
  }

  .quorum-helpers {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }

  .chip.warn {
    background: rgba(217, 119, 6, 0.16);
    color: var(--amber);
  }

  .chip.danger {
    background: rgba(220, 38, 38, 0.14);
    color: var(--red);
  }

  .cluster-inline-actions {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-shrink: 0;
  }

  .compact-btn {
    padding: 5px 10px;
    font-size: 12px;
  }

  .compact-divider {
    margin: 6px 0;
  }

  .helper-budget-controls {
    flex-shrink: 0;
  }

  .inline-field {
    display: flex;
    gap: 8px;
  }
  .icon-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    padding: 6px 8px;
  }

  .ui-icon {
    width: 16px;
    height: 16px;
    display: block;
  }

  .theme-segmented {
    display: inline-flex;
    align-items: center;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
    border-radius: 8px;
    padding: 2px;
    gap: 2px;
    flex-shrink: 0;
  }

  .theme-seg-btn {
    background: transparent;
    border: none;
    border-radius: 6px;
    padding: 4px 10px;
    font-size: 12px;
    font-weight: 500;
    color: var(--text-secondary);
  }

  .theme-seg-btn:hover:not(:disabled) {
    background: var(--bg-hover);
    color: var(--text);
  }

  .theme-seg-btn.active {
    background: var(--bg-elevated);
    color: var(--text);
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.12);
  }

  .device-label-input {
    flex: 1;
    min-width: 150px;
    max-width: 240px;
    padding: 5px 9px;
    border-radius: 7px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    color: inherit;
    font-size: 12.5px;
  }
</style>
