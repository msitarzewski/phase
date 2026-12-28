<script lang="ts">
  import { onMount, onDestroy, tick, untrack } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import { open as openDialog } from "@tauri-apps/plugin-dialog";
  import lucidLogo from "../src-tauri/icons/128x128@2x.png";
  import {
    applyDocumentTheme,
    autoDiscoverActive,
    detectJoinInputKind,
    findPairSession,
    formatSasCode,
    inviteExpiryLabel,
    inviteLinkForDaemon,
    inviteShareLink,
    isPairSessionTerminal,
    keepWarmControl,
    lucidApi,
    matchInviteJoin,
    nearbyDeviceName,
    nearbyUnavailableMessage,
    newRecentJoins,
    normalizeSpokenCode,
    pairAttemptsLabel,
    pairCountdownLabel,
    pairFailureMessage,
    pickSasSession,
    recentJoinKey,
    runtimeUpdateButton,
    sasAcceptsMutual,
    sasShareBackDefault,
    sharingAudience,
    sharingSummary,
    summarizeDetectedEngines,
    visibleNearbyPeers,
    type EnrollmentStatus,
    type InviteInspection,
    type JoinInputKind,
    type NearbyPeer,
    type NearbyPeersResponse,
    type PairSessionInfo,
    type OverviewPayload,
    type ModelEntry,
    type InviteResponse,
    type RecentJoinEvent,
    type SharingSnapshot,
    type ClusterPoolSummary,
    type ClusterQuorumModel,
    type ClusterSpreadMode,
    type ClusterStatusResponse,
    type PeerEntry,
    type DesktopUpdateCheck,
    type ThemePreference,
    type StarterModelItem,
    type StarterModelsStatus,
  } from "./lib/api";
  import { helpersToSave, moveGpu, orderGpus, THIS_DEVICE } from "./lib/gpuOrder";
  import {
    connectionPathLabel,
    enrollmentLabel,
    formatBytes,
    shortPeerId,
    sourceLabel,
    statusPillText,
  } from "./lib/format";
  import {
    summarizeServingActivity,
    type ServingActivitySummary,
  } from "./lib/monitorChart";
  import ChatPanel from "./lib/ChatPanel.svelte";
  import LumenControls from "./lib/LumenControls.svelte";
  import MonitorWindow from "./lib/MonitorWindow.svelte";
  import { lumenApi, type LumenProfile, type LumenStatus } from "./lib/lumenClient";
  import {
    capabilityApi,
    chatHistoryApi,
    type CapabilityCatalog,
    type ChatHistoryConfig,
  } from "./lib/chatClient";
  import OnboardingSheet from "./lib/OnboardingSheet.svelte";
  import CreateBootUsbModal from "./lib/CreateBootUsbModal.svelte";

  let imageWorkspace = $state(false);
  type SettingsTab = "general" | "sharing" | "resources" | "chat" | "images" | "about";
  let settingsTab = $state<SettingsTab>("general");
  let settingsBodyEl = $state<HTMLDivElement | null>(null);

  $effect(() => {
    // Reset Settings scroll position to top whenever Settings opens or tabs switch.
    const open = showSettingsModal;
    const _tab = settingsTab;
    void _tab;
    if (open && settingsBodyEl) {
      settingsBodyEl.scrollTop = 0;
    }
  });
  let deviceNameDraft = $state("");
  let savingDeviceName = $state(false);
  let changingModelStorage = $state(false);
  let modelStorageError = $state<string | null>(null);
  let lumenStatus = $state<LumenStatus>({
    configured: false,
    max_vram_gib: 8,
    cluster_enabled: false,
    distributed_ready: false,
    models: [],
  });
  let lumenLoading = $state(false);
  let lumenError = $state<string | null>(null);
  let pendingImageToolEnabled = $state<boolean | null>(null);
  let lumenRefreshKey = $state(0);

  let overview = $state<OverviewPayload | null>(null);
  let pendingSidebarOpen = $state<boolean | null>(null);
  let chatSidebarOpen = $derived(
    pendingSidebarOpen ?? overview?.status.chat_sidebar_open ?? true,
  );
  let lumenToolsEnabled = $derived(
    pendingImageToolEnabled ?? overview?.status.chat_image_tool_enabled ?? true,
  );
  let loading = $state(true);
  let bootError = $state<string | null>(null);
  let replacingEngine = $state(false);
  let engineConflict = $derived(
    Boolean(bootError && bootError.toLowerCase().includes("already running"))
  );
  let busy = $state(false);
  let runtimeBusy = $state(false);
  let errorBanner = $state<string | null>(null);
  let toast = $state<string | null>(null);

  let search = $state("");
  let filter = $state<"all" | "local" | "sharing" | "fits_pool">("all");
  let selectedId = $state<string | null>(null);
  let showDetails = $state(false);

  // Modals / Sheets
  let showJoinModal = $state(false);
  let joinInput = $state("");
  let joinError = $state<string | null>(null);
  // Join flow: inspect (preview) → join → poll enrollment until authorized/failed.
  type JoinPhase = "idle" | "verifying" | "connecting" | "connected" | "failed";
  let joinPhase = $state<JoinPhase>("idle");
  /** The stepper step that failed: 0 = invite, 1 = connecting. */
  let joinFailedStep = $state(0);
  let joinAcceptedMutual = $state(false);
  let joinRun = 0;
  let joinInspection = $state<InviteInspection | null>(null);
  /** The normalized invite `joinInspection` / `joinInspectError` describe. */
  let joinInspectionFor = $state("");
  let joinInspectError = $state<string | null>(null);
  let joinShareBack = $state(false);
  let inspectSeq = 0;
  /** The Join box takes an invite link or a spoken pairing code. */
  let joinInputKind = $derived<JoinInputKind>(detectJoinInputKind(joinInput));
  /** The invite link to preview and join; empty unless the box holds one. */
  let joinInviteLink = $derived(joinInputKind === "invite_link" ? inviteLinkForDaemon(joinInput) : "");
  /** The spoken code to pair with; empty unless the box holds one. */
  let joinSpokenCode = $derived(joinInputKind === "spoken_code" ? normalizeSpokenCode(joinInput) : "");
  /**
   * Share back after a spoken-code pairing (applies when the inviter asked for
   * a Mutual Circle). On by default: the code was read out live, by someone the
   * joiner is talking to. Untick to join as a One-Way Guest.
   */
  let joinCodeShareBack = $state(true);
  /** What the current join used, so its stepper keeps its labels. */
  let joinRunKind = $state<"invite_link" | "spoken_code">("invite_link");
  let joinBusy = $derived(joinPhase === "verifying" || joinPhase === "connecting");
  const JOIN_POLL_MS = 1500;
  // lucidd fails a pending enrollment itself after 120 s.
  const JOIN_UI_DEADLINE_MS = 150_000;
  const LINK_JOIN_STEPS = ["Invite verified", "Connecting to Circle…", "Connected!"];
  const CODE_JOIN_STEPS = ["Inviter reached", "Checking code securely…", "Connected!"];

  let showInviteModal = $state(false);
  let activeInvite = $state<InviteResponse | null>(null);
  /** How the Share modal hands out an invite. */
  type ShareMode = "code" | "link" | "nearby";
  let shareMode = $state<ShareMode>("link");
  /** The role selected in the Share modal; every mode follows it. */
  let inviteMutual = $state(true);
  /** The role the current link was minted for. */
  let inviteLinkMutual = $state(true);
  let inviteMinting = $state(false);
  let inviteError = $state<string | null>(null);
  let inviteMintSeq = 0;
  /** recent_joins keys present when the current link was minted. */
  let inviteBaselineKeys = $state<string[] | null>(null);
  let inviteJoined = $derived.by<RecentJoinEvent | null>(() => {
    if (!showInviteModal || !activeInvite) return null;
    return matchInviteJoin(activeInvite, inviteBaselineKeys, overview?.recent_joins);
  });
  /** Ticks while an invite modal is open so expiry labels stay current. */
  let nowMs = $state(Date.now());
  let joinToast = $state<{ title: string; detail: string; mutual: boolean } | null>(null);
  let joinToastTimer: ReturnType<typeof setTimeout> | null = null;
  /** recent_joins already seen; null until the first overview that reports them. */
  let seenJoinKeys: Set<string> | null = null;

  // Phase 2 pairing. Spoken Code (inviter side): this device's live PAKE code.
  let pairCode = $state<PairSessionInfo | null>(null);
  let pairCodeBusy = $state(false);
  let pairCodeError = $state<string | null>(null);
  /** get_pending_pairs, polled after the code was made, no longer lists it. */
  let pairCodeGone = $state(false);
  /** Poll issue number when `pairCode` was made; only later polls can report it gone. */
  let pairCodeSince = 0;
  let pairCodeSeq = 0;

  // Nearby on Wi-Fi (mDNS): listed, and this device kept discoverable, only
  // while Share → Nearby or Join a Circle is open.
  const NEARBY_POLL_MS = 2000;
  let nearby = $state<NearbyPeersResponse | null>(null);
  let nearbyError = $state<string | null>(null);
  let nearbyPairingPeerId = $state<string | null>(null);
  let nearbyGen = 0;
  let visibleNearby = $derived(visibleNearbyPeers(nearby?.peers));
  let nearbyWanted = $derived((showInviteModal && shareMode === "nearby") || showJoinModal);
  /** lucidd reports this device discoverable (discoverable_until still ahead). */
  let discoverableUntilMs = $state(0);
  let discoverableActive = $state(false);

  // get_pending_pairs, polled while anything here may be pairing.
  const PAIR_POLL_MS = 1200;
  let pendingPairs = $state<PairSessionInfo[]>([]);
  /** Issue number of the poll whose answer `pendingPairs` holds. */
  let pendingPairsSeq = $state(0);
  let pairPollIssued = 0;
  let pairPollError = $state<string | null>(null);

  // 6-digit SAS confirmation sheet for Nearby pairing (initiator and responder).
  let sasSession = $state<PairSessionInfo | null>(null);
  let sasOpen = $derived(sasSession !== null);
  /** Poll issue number when the sheet took its session; only later polls can report it gone. */
  let sasSince = 0;
  let sasGone = $state(false);
  let sasAcceptMutual = $state(false);
  let sasBusy = $state(false);
  let sasError = $state<string | null>(null);
  /** SAS sessions finished, cancelled or dismissed here: never shown again. */
  const sasHandled = new Set<string>();
  /** Peers this window already announced as paired, so a recent_joins toast doesn't repeat it. */
  const pairAnnouncedPeers = new Set<string>();
  let pairPollWanted = $derived(showInviteModal || showJoinModal || sasOpen || discoverableActive);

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
  let clusterSpreadMode = $state<ClusterSpreadMode>("local_first");
  let clusterPauseOnRelayed = $state<boolean>(true);
  let clusterExcludeLocal = $state<boolean>(false);
  /** Saved GPU fill order; empty means automatic. */
  let clusterGpuOrder = $state<string[]>([]);
  /** Order shown while a row is being dragged. */
  let gpuOrderPreview = $state<string[] | null>(null);
  let draggedGpu = $state<string | null>(null);
  let gpuOrderAnnouncement = $state("");
  let queuedGpuOrder: string[] | null = null;
  let savingGpuOrder = false;
  let savingClusterPolicy = $state(false);
  let clusterHelperBudgetPreset = $state<string>("auto");
  let clusterHelperBudgetCustomGb = $state<string>("");
  let savingHelperBudget = $state(false);
  let rebalancing = $state(false);
  let clusterStatus = $derived(clusterResponse?.status ?? null);
  let clusterQuorum = $derived(clusterStatus?.quorum ?? clusterResponse?.quorum ?? []);
  let gpuPool = $derived.by<ClusterPoolSummary | null>(() => {
    if (!overview) return null;
    if (overview.pool) return overview.pool;
    const localUsable =
      overview.status.cluster_helper_budget_bytes ??
      overview.probe?.hardware.recommended_max_model_bytes ??
      0;
    if (localUsable <= 0 && !overview.probe) return null;
    return {
      cluster_enabled: Boolean(overview.status.cluster_enabled),
      spread_mode: overview.status.cluster_spread_mode ?? "local_first",
      pause_on_relayed: overview.status.cluster_pause_on_relayed ?? true,
      local_usable_bytes: localUsable,
      local_backend: overview.probe?.hardware.gpu_backend ?? "cpu",
      total_pool_bytes: localUsable,
      online_helpers: [],
    };
  });
  let clusterHelperCandidates = $derived.by(() => {
    const map = new Map<string, PeerEntry>();
    for (const peer of clusterStatus?.connected_peers ?? []) {
      if (peer.authorized === true) {
        map.set(peer.peer_id, peer);
      }
    }
    for (const enrolledId of clusterStatus?.enrolled_peers ?? []) {
      if (!map.has(enrolledId)) {
        map.set(enrolledId, { peer_id: enrolledId, path: null, authorized: true });
      }
    }
    for (const savedId of clusterStatus?.cluster_rpc_peers ?? []) {
      if (!map.has(savedId)) {
        map.set(savedId, { peer_id: savedId, path: null, authorized: true });
      }
    }
    const automatic = [...map.values()].sort((a, b) => {
      const aOnline = a.path !== null && a.path !== undefined;
      const bOnline = b.path !== null && b.path !== undefined;
      if (aOnline !== bOnline) return aOnline ? -1 : 1;
      const aSelected = Boolean(clusterSelectedPeers[a.peer_id]);
      const bSelected = Boolean(clusterSelectedPeers[b.peer_id]);
      if (aSelected !== bSelected) return aSelected ? -1 : 1;
      const room =
        (peerMetadataFor(b.peer_id)?.usable_bytes ?? 0) -
        (peerMetadataFor(a.peer_id)?.usable_bytes ?? 0);
      return room || a.peer_id.localeCompare(b.peer_id);
    });
    const order = orderGpus(
      automatic.map((peer) => peer.peer_id),
      clusterGpuOrder,
    );
    return clusterGpuOrder.length === 0
      ? automatic
      : automatic.sort((a, b) => order.indexOf(a.peer_id) - order.indexOf(b.peer_id));
  });
  let gpuOrder = $derived(
    gpuOrderPreview ??
      orderGpus(
        clusterHelperCandidates.map((peer) => peer.peer_id),
        clusterGpuOrder,
      ),
  );
  /** The chosen helpers, in the order a manual tensor split counts them. */
  let splitHelpers = $derived(
    helpersToSave(
      clusterHelperCandidates
        .map((peer) => peer.peer_id)
        .filter((id) => Boolean(clusterSelectedPeers[id])),
      clusterStatus?.cluster_rpc_peers ?? [],
    ),
  );
  /** The devices that take part, in fill order (for the numbers in the list). */
  let activeGpuOrder = $derived(
    gpuOrder.filter((id) =>
      id === THIS_DEVICE ? !clusterExcludeLocal : Boolean(clusterSelectedPeers[id]),
    ),
  );

  function peerMetadataFor(peerId: string) {
    return clusterStatus?.peer_metadata?.[peerId] ?? null;
  }

  function peerDisplayPlaceholder(peerId: string): string {
    const remoteName = peerMetadataFor(peerId)?.device_name?.trim();
    if (remoteName) return remoteName;
    return `Name device (${shortPeerId(peerId)})`;
  }

  function peerHardwareChip(peerId: string): string | null {
    const meta = peerMetadataFor(peerId);
    if (!meta) return null;
    const parts: string[] = [];
    if (meta.hardware_summary) {
      parts.push(meta.hardware_summary);
    } else if (meta.backend) {
      parts.push(meta.backend.toUpperCase());
    }
    if (meta.usable_bytes > 0) {
      const gb = Math.round(meta.usable_bytes / GIB_BYTES);
      if (gb > 0) parts.push(`${gb} GB usable`);
    }
    return parts.length > 0 ? parts.join(" · ") : null;
  }

  function peerStatusHint(
    peerId: string,
    connected: boolean,
  ): { text: string; tone: "warn" | "danger" } | null {
    const meta = peerMetadataFor(peerId);
    if (!meta) return null;
    if (meta.status === "refused") {
      const reason = (meta.refusal_reason ?? "").toLowerCase();
      if (reason.includes("not an enrolled")) {
        return { text: "Needs reciprocal invite", tone: "warn" };
      }
      if (reason.includes("cluster mode is disabled")) {
        return { text: "Cluster off on device", tone: "warn" };
      }
      if (reason.includes("paused") || reason.includes("battery")) {
        return { text: "Paused", tone: "warn" };
      }
      if (reason.includes("in use")) {
        // Its last word before it went away says nothing about now.
        return connected ? { text: "In use by another computer", tone: "warn" } : null;
      }
      return { text: "Refused", tone: "danger" };
    }
    if (meta.status === "update_required") {
      return { text: "Update needed", tone: "warn" };
    }
    return null;
  }
  interface CircleDeviceItem {
    peer_id: string;
    path: string | null;
    online: boolean;
  }
  let trustedCircleDevices = $derived.by<CircleDeviceItem[]>(() => {
    const byId = new Map<string, CircleDeviceItem>();
    for (const peer of overview?.peers ?? []) {
      if (peer.authorized === true) {
        byId.set(peer.peer_id, {
          peer_id: peer.peer_id,
          path: peer.path ?? null,
          online: true,
        });
      }
    }
    for (const peerId of overview?.enrolled_peers ?? []) {
      if (!byId.has(peerId)) {
        byId.set(peerId, { peer_id: peerId, path: null, online: false });
      }
    }
    return [...byId.values()].sort((a, b) => {
      if (a.online !== b.online) return a.online ? -1 : 1;
      return a.peer_id.localeCompare(b.peer_id);
    });
  });
  /** What this computer shares right now, for Settings → Sharing. */
  let sharingSnapshot = $derived.by<SharingSnapshot | null>(() => {
    if (!overview) return null;
    const status = overview.status;
    const shared = overview.models.filter((m) => m.providing);
    const sharedBytes = shared.reduce((sum, m) => sum + Math.max(0, m.size_bytes || 0), 0);
    return {
      providing: status.providing_enabled,
      paused: status.policy.manual_pause,
      publicDonate: Boolean(status.public_donate_enabled),
      gpuPooling: Boolean(status.cluster_enabled),
      sharedModelCount: shared.length > 0 ? shared.length : status.providing_models.length,
      sharedModelSize: shared.length > 0 && sharedBytes > 0 ? formatBytes(sharedBytes) : null,
      circleDeviceCount: trustedCircleDevices.length,
    };
  });
  let savingPeerLabels = $state(false);
  let peerLabelsError = $state<string | null>(null);
  let confirmRevokePeerId = $state<string | null>(null);
  let revokingPeerId = $state<string | null>(null);

  async function handleRevokePeer(peerId: string) {
    if (confirmRevokePeerId !== peerId) {
      confirmRevokePeerId = peerId;
      return;
    }
    revokingPeerId = peerId;
    peerLabelsError = null;
    try {
      await lucidApi.revokePeer(peerId);
      confirmRevokePeerId = null;
      await refresh(true);
      if (showClusterModal) {
        await loadClusterStatus();
      }
    } catch (err) {
      peerLabelsError = err instanceof Error ? err.message : String(err);
    } finally {
      revokingPeerId = null;
    }
  }
  let clientOnlyMode = $derived(
    Boolean(overview?.status.tor_socks5_active) ||
      overview?.probe?.hardware.can_contribute === false,
  );
  let showAdvancedConsole = $state(false);
  let consumerView = $derived(
    clientOnlyMode && (Boolean(overview?.status.tor_socks5_active) || !showAdvancedConsole),
  );
  let clusterMemory = $derived(formatBytes(clusterStatus?.local_node?.available_memory_bytes ?? 0, true));
  let deviceEnrollment = $derived(enrollmentLabel(overview?.status.enrollment?.state));
  let showSettingsModal = $state(false);
  let showBootUsbModal = $state(false);
  // Bridged Local Studios (e.g. Racksworth) sharing capabilities with lucidd.
  let capabilityCatalog = $state<CapabilityCatalog | null>(null);
  let capabilityCatalogError = $state<string | null>(null);
  let capabilityCatalogLoading = $state(false);
  async function loadCapabilityCatalog() {
    if (capabilityCatalogLoading) return;
    capabilityCatalogLoading = true;
    try {
      capabilityCatalog = await capabilityApi.list();
      capabilityCatalogError = null;
    } catch (err) {
      capabilityCatalog = null;
      capabilityCatalogError = err instanceof Error ? err.message : String(err);
    } finally {
      capabilityCatalogLoading = false;
    }
  }
  // Load once each time General settings opens; overview polling does not re-run it.
  const studiosVisible = $derived(
    showSettingsModal && settingsTab === "general" && !overview?.status.tor_socks5_active,
  );
  $effect(() => {
    if (studiosVisible) untrack(() => void loadCapabilityCatalog());
  });
  function heartbeatAge(lastHeartbeatMs: number): string {
    const seconds = Math.max(0, Math.round((Date.now() - lastHeartbeatMs) / 1000));
    if (seconds < 5) return "active now";
    if (seconds < 90) return `active ${seconds}s ago`;
    return `last seen ${Math.round(seconds / 60)} min ago`;
  }

  let showModelsModal = $state(false);
  let modelsTab = $state<"text" | "images">("text");
  let lumenModalBusy = $state<string | null>(null);
  let lumenModalError = $state("");
  let showLocalImageImport = $state(false);
  let localImportProfile = $state<LumenProfile>("flux3-klein");
  let reloadingModels = $state(false);
  let discoveringModels = $state(false);
  let pendingAutoDiscover = $state<boolean | null>(null);
  let autoDiscoverError = $state<string | null>(null);
  let autoDiscoverEnabled = $derived(
    autoDiscoverActive(overview?.status, overview?.probe),
  );
  let detectedEnginesSummary = $derived(
    summarizeDetectedEngines(overview?.probe?.existing_inference),
  );
  let showTourModal = $state(false);
  let tourStep = $state(0);
  let showAboutModal = $state(false);
  let showAppMenu = $state(false);
  let appMenuEl: HTMLDivElement | undefined = $state(undefined);
  let chatHistoryConfig = $state<ChatHistoryConfig>({
    enabled: false,
    tor_locked: false,
    thread_count: 0,
  });
  let savingChatHistory = $state(false);
  let historyVersion = $state(0);
  let chatInitialModel = $state<string | null>(null);
  let chatModels = $derived(
    (overview?.models ?? [])
      .filter((m) => m.pool_mode !== "needs_memory" && (m.can_request || m.available_locally))
      .map((m) => m.name),
  );
  let visionModels = $derived(
    (overview?.models ?? [])
      .filter(
        (m) =>
          Boolean(m.supports_vision) &&
          m.pool_mode !== "needs_memory" &&
          (m.can_request || m.available_locally),
      )
      .map((m) => m.name),
  );
  let publicPoolModels = $derived(
    (overview?.models ?? [])
      .filter((m) => Boolean(m.public_pool) || m.source === "public_pool")
      .map((m) => m.name),
  );
  let publicPoolConnecting = $derived(
    Boolean(
      overview?.status.public_consume_enabled &&
        !overview?.status.tor_socks5_active &&
        publicPoolModels.length === 0 &&
        chatModels.length === 0 &&
        !imageWorkspace,
    ),
  );
  let publicPoolWaitTimedOut = $state(false);
  let publicPoolPollNonce = $state(0);
  let refreshingPublicPool = $state(false);

  $effect(() => {
    void publicPoolPollNonce;
    if (!publicPoolConnecting) {
      publicPoolWaitTimedOut = false;
      return;
    }
    let ticks = 0;
    const timer = setInterval(() => {
      if (typeof document !== "undefined" && document.hidden) return;
      ticks += 1;
      void refresh(true);
      if (ticks >= 10) {
        publicPoolWaitTimedOut = true;
        clearInterval(timer);
      }
    }, 1500);
    return () => clearInterval(timer);
  });

  $effect(() => {
    if (consumerView) {
      showModelsModal = false;
    }
  });

  // Permission-first modal before enabling providing or installing runtime
  let pendingProvideModel = $state<ModelEntry | null>(null);
  let chatUrlDraft = $state("http://localhost:3000");
  let pendingContextSize = $state<number | null>(null);
  let contextSizeError = $state<string | null>(null);
  let pendingKvCacheQ8 = $state<boolean | null>(null);
  let pendingOutputTokens = $state<number | null>(null);
  let outputTokensError = $state<string | null>(null);
  let pendingAutoCompact = $state<boolean | null>(null);
  let autoCompactError = $state<string | null>(null);
  let themePref = $state<ThemePreference>("system");
  let savingTheme = $state(false);
  let kvCacheQ8Error = $state<string | null>(null);
  let updateCheck = $state<DesktopUpdateCheck | null>(null);
  let checkingUpdate = $state(false);
  let installingUpdate = $state(false);
  let updateNotice = $state<string | null>(null);

  interface BootStageEvent {
    step: "engine" | "gpu" | "models" | "circle" | "ready" | string;
    pct: number;
    label: string;
  }

  const BOOT_STEPS = [
    { id: "engine", label: "Engine" },
    { id: "gpu", label: "GPU" },
    { id: "models", label: "Models" },
    { id: "circle", label: "Circle" },
  ] as const;

  const SETUP_COMPLETE_STORAGE_KEY = "lucid:setup_complete";
  let previouslySetUp = $state<boolean>(
    (() => {
      try {
        return typeof localStorage !== "undefined" &&
          localStorage.getItem(SETUP_COMPLETE_STORAGE_KEY) === "1";
      } catch {
        return false;
      }
    })(),
  );
  let bootSyncExpired = $state(false);
  let bootPollTimer: ReturnType<typeof setInterval> | null = null;
  let bootGraceTimer: ReturnType<typeof setTimeout> | null = null;
  let liveBootStage = $state<BootStageEvent | null>(null);
  let unlistenBootStage: (() => void) | null = null;

  let isAlreadySetUp = $derived(
    previouslySetUp ||
      Boolean(overview?.status.onboarding_completed) ||
      trustedCircleDevices.length > 0 ||
      (overview?.models.length ?? 0) > 0,
  );
  let showBootLoading = $derived.by(() => {
    if (chatModels.length > 0) return false;
    if (loading || !overview) return true;
    if (!bootSyncExpired && isAlreadySetUp && trustedCircleDevices.length > 0) {
      return true;
    }
    return false;
  });
  let bootProgress = $derived.by(() => {
    if (loading || !overview) {
      if (liveBootStage) {
        return {
          stepId: liveBootStage.step,
          pct: liveBootStage.pct,
          label: liveBootStage.label,
        };
      }
      return {
        stepId: "engine",
        pct: 14,
        label: "Starting local engine",
      };
    }
    const activeQuorum = clusterQuorum.find(
      (q) => q.state === "loading" || q.state === "waiting",
    );
    if (activeQuorum) {
      return {
        stepId: "circle",
        pct: 92,
        label: `Loading slices (${activeQuorum.online_slices}/${activeQuorum.required_slices})`,
      };
    }
    if (overview.status.state !== "connected" && trustedCircleDevices.length > 0) {
      return {
        stepId: "circle",
        pct: 86,
        label: "Connecting Trusted Circle",
      };
    }
    const onlineCount = trustedCircleDevices.filter((d) => d.online).length;
    return {
      stepId: "circle",
      pct: 92,
      label:
        onlineCount > 0
          ? `Syncing models (${onlineCount} online)`
          : "Syncing Trusted Circle",
    };
  });
  let activeBootStepIndex = $derived.by(() => {
    if (bootProgress.stepId === "ready") return BOOT_STEPS.length;
    const idx = BOOT_STEPS.findIndex((s) => s.id === bootProgress.stepId);
    return idx >= 0 ? idx : 0;
  });

  let pollTimer: ReturnType<typeof setInterval> | null = null;
  let unlistenDeepLink: (() => void) | null = null;
  let unlistenPopoverAction: (() => void) | null = null;
  let unlistenMonitorPanel: (() => void) | null = null;

  $effect(() => {
    if (
      overview &&
      (overview.status.onboarding_completed ||
        overview.models.length > 0 ||
        trustedCircleDevices.length > 0)
    ) {
      if (!previouslySetUp) previouslySetUp = true;
      try {
        localStorage.setItem(SETUP_COMPLETE_STORAGE_KEY, "1");
      } catch {
        // ignore storage restrictions
      }
    }
  });

  $effect(() => {
    if (showBootLoading && !loading && !bootError) {
      if (!bootPollTimer) {
        bootPollTimer = setInterval(() => {
          if (document.hidden || bootError) return;
          void refresh(true);
          if (overview?.status.cluster_enabled) {
            void loadClusterStatus(true);
          }
        }, 1500);
      }
    } else if (bootPollTimer) {
      clearInterval(bootPollTimer);
      bootPollTimer = null;
    }
  });

  function showToast(msg: string) {
    toast = msg;
    setTimeout(() => {
      if (toast === msg) toast = null;
    }, 3200);
  }

  /** Returns this call's payload so callers can read state fetched after their own action. */
  async function refresh(silent = false): Promise<OverviewPayload | null> {
    try {
      const data = await lucidApi.getOverview();
      overview = data;
      bootError = null;
      if (!showSettingsModal) chatUrlDraft = data.status.chat_app_url;
      if (!selectedId || !data.models.some((m) => m.id === selectedId)) {
        selectedId = data.models[0]?.id ?? null;
      }
      if (!silent) errorBanner = null;
      return data;
    } catch (err) {
      const msg = err instanceof Error ? err.message : String(err);
      if (!overview) {
        bootError = msg;
      } else if (!silent) {
        errorBanner = msg;
      }
      return null;
    } finally {
      loading = false;
    }
  }

  function peerFriendlyName(peerId: string): string {
    return (
      overview?.status.peer_labels?.[peerId]?.trim() ||
      peerMetadataFor(peerId)?.device_name?.trim() ||
      shortPeerId(peerId)
    );
  }

  function showJoinToast(joins: RecentJoinEvent[]) {
    const latest = joins[joins.length - 1];
    if (!latest) return;
    const mutual = latest.mutual;
    const title =
      joins.length > 1
        ? `${joins.length} new devices joined your Circle`
        : mutual
          ? "New device joined your Circle (Mutual)"
          : "New guest joined your Circle";
    const detail = mutual
      ? `${peerFriendlyName(latest.peer_id)} · you both share models and can pool GPUs`
      : `${peerFriendlyName(latest.peer_id)} · they can use your models`;
    joinToast = { title, detail, mutual };
    if (joinToastTimer) clearTimeout(joinToastTimer);
    joinToastTimer = setTimeout(() => {
      joinToast = null;
      joinToastTimer = null;
    }, 10_000);
  }

  function dismissJoinToast() {
    joinToast = null;
    if (joinToastTimer) clearTimeout(joinToastTimer);
    joinToastTimer = null;
  }

  // Toast each device that newly completes enrollment through our invites. The
  // first overview that reports joins only primes the seen set, so joins from
  // before launch never fire.
  $effect(() => {
    const joins = overview?.recent_joins;
    if (!joins) return;
    untrack(() => {
      if (seenJoinKeys === null) {
        seenJoinKeys = new Set(joins.map(recentJoinKey));
        return;
      }
      const unseen = newRecentJoins(seenJoinKeys, joins);
      if (unseen.length === 0) return;
      for (const join of unseen) seenJoinKeys.add(recentJoinKey(join));
      // A spoken-code or Nearby pairing already announced itself here.
      const fresh = unseen.filter((join) => !pairAnnouncedPeers.delete(join.peer_id));
      if (fresh.length === 0) return;
      // Our own join has its stepper.
      if (joinBusy || joinPhase === "connected") return;
      if (showInviteModal) {
        const modalInviteId = activeInvite?.invitation_id?.trim();
        // Pre-fix daemon without invitation_id: let the modal claim the join.
        if (!modalInviteId) return;
        // Toast any background join for a *different* invite while this modal waits.
        const background = fresh.filter((join) => join.invitation_id !== modalInviteId);
        if (background.length > 0) showJoinToast(background);
        return;
      }
      showJoinToast(fresh);
    });
  });

  // Watch for the invited device while the Share modal waits on it.
  $effect(() => {
    if (!showInviteModal || shareMode !== "link" || !activeInvite || inviteJoined) return;
    const timer = setInterval(() => {
      if (!document.hidden) void refresh(true);
    }, JOIN_POLL_MS);
    return () => clearInterval(timer);
  });

  $effect(() => {
    if (!showInviteModal && !showJoinModal) return;
    // The spoken code's 5-minute countdown shows seconds.
    const intervalMs = showInviteModal && shareMode === "code" ? 1000 : 15_000;
    untrack(() => (nowMs = Date.now()));
    const timer = setInterval(() => (nowMs = Date.now()), intervalMs);
    return () => clearInterval(timer);
  });

  // Nearby on Wi-Fi: list nearby devices and stay discoverable while wanted;
  // stop advertising as soon as nothing here wants it.
  $effect(() => {
    if (!nearbyWanted) return;
    return untrack(() => startNearbyPolling());
  });

  function noteDiscoverable(res: NearbyPeersResponse) {
    discoverableUntilMs = typeof res.discoverable_until === "number" ? res.discoverable_until * 1000 : 0;
  }

  function startNearbyPolling(): () => void {
    const gen = ++nearbyGen;
    let inFlight: Promise<void> | null = null;
    const tick = () => {
      if (inFlight || document.hidden) return;
      inFlight = lucidApi
        .listNearbyPeers(true)
        .then(
          (res) => {
            if (gen !== nearbyGen) return;
            nearby = res;
            nearbyError = null;
            noteDiscoverable(res);
          },
          (err) => {
            if (gen === nearbyGen) nearbyError = err instanceof Error ? err.message : String(err);
          },
        )
        .finally(() => {
          inFlight = null;
        });
    };
    tick();
    const timer = setInterval(tick, NEARBY_POLL_MS);
    return () => {
      clearInterval(timer);
      nearbyGen += 1;
      // Disarm only after an arm still in flight lands — and skip if reopened meanwhile.
      void (inFlight ?? Promise.resolve())
        .then(() => {
          if (nearbyGen !== gen + 1) return null;
          return lucidApi.listNearbyPeers(false);
        })
        .then(
          (res) => {
            if (res && nearbyGen === gen + 1) {
              nearby = res;
              noteDiscoverable(res);
            }
          },
          // Best effort: lucidd ends discoverability by itself 120 s after the last arm.
          () => {},
        );
    };
  }

  // While lucidd reports this device discoverable, a nearby device may ask to pair.
  $effect(() => {
    const remaining = discoverableUntilMs - Date.now();
    if (remaining <= 0) {
      discoverableActive = false;
      return;
    }
    discoverableActive = true;
    const timer = setTimeout(() => (discoverableActive = false), remaining);
    return () => clearTimeout(timer);
  });

  $effect(() => {
    if (!pairPollWanted) return;
    return untrack(() => startPairPolling());
  });

  function startPairPolling(): () => void {
    let stopped = false;
    let inFlight = false;
    const tick = async () => {
      if (inFlight || document.hidden) return;
      inFlight = true;
      const seq = ++pairPollIssued;
      try {
        const res = await lucidApi.getPendingPairs();
        if (stopped) return;
        pendingPairs = res.sessions;
        pendingPairsSeq = seq;
        pairPollError = null;
      } catch (err) {
        if (!stopped) pairPollError = err instanceof Error ? err.message : String(err);
      } finally {
        inFlight = false;
      }
    };
    void tick();
    const timer = setInterval(() => void tick(), PAIR_POLL_MS);
    return () => {
      stopped = true;
      clearInterval(timer);
    };
  }

  $effect(() => {
    const sessions = pendingPairs;
    const seq = pendingPairsSeq;
    untrack(() => reconcilePairSessions(sessions, seq));
  });

  /** Fold one get_pending_pairs answer into the spoken code and the SAS sheet. */
  function reconcilePairSessions(sessions: PairSessionInfo[], seq: number) {
    if (pairCode && !pairCodeGone && !isPairSessionTerminal(pairCode.state)) {
      const fresh = findPairSession(sessions, pairCode.session_id);
      if (fresh) {
        pairCode = fresh;
        if (fresh.state === "completed") {
          announcePairedPeer(fresh.peer_id);
          void refresh(true);
        }
      } else if (seq > pairCodeSince) {
        pairCodeGone = true;
      }
    }
    if (sasSession) {
      if (sasGone || isPairSessionTerminal(sasSession.state)) return;
      const fresh = findPairSession(sessions, sasSession.session_id);
      if (fresh) {
        sasSession = fresh;
        if (fresh.state === "completed") finishSasPairing(fresh);
      } else if (seq > sasSince) {
        sasGone = true;
      }
      return;
    }
    const next = pickSasSession(sessions, sasHandled);
    if (next) showSasSheet(next);
  }

  function announcePairedPeer(peerId: string | null | undefined) {
    if (peerId) pairAnnouncedPeers.add(peerId);
  }

  // Debounced, read-only preview of the pasted invite.
  $effect(() => {
    if (!showJoinModal) return;
    const invitation = joinInviteLink;
    return untrack(() => scheduleInviteInspection(invitation));
  });

  function scheduleInviteInspection(invitation: string): (() => void) | undefined {
    // A running join inspects for itself and locks the input.
    if (joinBusy) return;
    const seq = ++inspectSeq;
    if (!invitation || invitation === joinInspectionFor) {
      if (!invitation) {
        joinInspection = null;
        joinInspectionFor = "";
        joinInspectError = null;
      }
      return;
    }
    const timer = setTimeout(() => void runInviteInspection(invitation, seq), 350);
    return () => clearTimeout(timer);
  }

  async function runInviteInspection(invitation: string, seq: number): Promise<InviteInspection | null> {
    try {
      const result = await lucidApi.inspectInvite(invitation);
      if (seq !== inspectSeq) return result;
      joinInspection = result;
      joinInspectError = null;
      // Default-deny: explicit opt-in consent required on every newly inspected invite.
      joinShareBack = false;
      return result;
    } catch (err) {
      if (seq !== inspectSeq) return null;
      joinInspection = null;
      joinInspectError = err instanceof Error ? err.message : String(err);
      return null;
    } finally {
      if (seq === inspectSeq) {
        joinInspectionFor = invitation;
      }
    }
  }

  let monitorPanelOpen = $state(false);
  let servingActivity = $state<ServingActivitySummary | null>(null);
  let servingPollTimer: ReturnType<typeof setInterval> | null = null;

  async function refreshServingActivity() {
    if (!overview || overview.status.state !== "connected" || bootError) return;
    try {
      const data = await lucidApi.getTelemetry();
      servingActivity = summarizeServingActivity(
        data.active_requests,
        data.recent_requests,
      );
    } catch {
      // Non-fatal ambient telemetry poll.
    }
  }

  async function handleRetryBoot() {
    bootError = null;
    errorBanner = null;
    liveBootStage = null;
    loading = true;
    await refresh(false);
  }

  async function handleTakeoverEngine() {
    replacingEngine = true;
    bootError = null;
    errorBanner = null;
    liveBootStage = { step: "engine", pct: 16, label: "Stopping previous LUCID engine" };
    loading = true;
    try {
      const data = await lucidApi.takeoverExistingEngine();
      overview = data;
      bootError = null;
      if (!showSettingsModal) chatUrlDraft = data.status.chat_app_url;
      if (!selectedId || !data.models.some((m) => m.id === selectedId)) {
        selectedId = data.models[0]?.id ?? null;
      }
      showToast("Connected to local engine");
    } catch (err) {
      bootError = err instanceof Error ? err.message : String(err);
    } finally {
      replacingEngine = false;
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
    unlistenMonitorPanel = await listen<boolean>("lucid-monitor-panel", (event) => {
      monitorPanelOpen = event.payload === true;
    });
    void lucidApi
      .getMonitorPanelOpen()
      .then((open) => {
        if (open) monitorPanelOpen = true;
      })
      .catch(() => {});
    unlistenBootStage = await listen<BootStageEvent>("lucid-boot-stage", (event) => {
      const payload = event.payload;
      if (!payload || typeof payload.label !== "string") return;
      if (!liveBootStage || payload.pct >= liveBootStage.pct) {
        liveBootStage = payload;
      }
    });
    bootGraceTimer = setTimeout(() => {
      bootSyncExpired = true;
    }, 18000);
    await refresh();
    void refreshServingActivity();
    if (!overview?.status.tor_socks5_active) {
      void handleCheckForUpdate(true);
    }
    pollTimer = setInterval(() => {
      if (document.hidden || bootError) return;
      void refresh(true);
      if (showClusterModal || showSettingsModal) void loadClusterStatus(true);
    }, 10000);
    servingPollTimer = setInterval(() => {
      if (document.hidden || bootError) return;
      void refreshServingActivity();
    }, 3000);

    unlistenDeepLink = await listen<string>("lucid-invitation", (event) => {
      if (typeof event.payload === "string" && event.payload.trim().length > 0) {
        openJoinModal(event.payload.trim());
      }
    });

    unlistenPopoverAction = await listen<string>("lucid-popover-action", (event) => {
      const action = event.payload;
      showAppMenu = false;
      if (action === "chat") {
        showSettingsModal = false;
        showBootUsbModal = false;
        showModelsModal = false;
        showTourModal = false;
        showAboutModal = false;
        showJoinModal = false;
        showPeersModal = false;
        showClusterModal = false;
      } else if (action === "pair") {
        showSettingsModal = false;
        showBootUsbModal = false;
        showModelsModal = false;
        showTourModal = false;
        showAboutModal = false;
        showPeersModal = false;
        showClusterModal = false;
        openJoinModal();
      } else if (action === "onboarding") {
        showBootUsbModal = false;
        showModelsModal = false;
        showTourModal = false;
        showAboutModal = false;
        showJoinModal = false;
        showPeersModal = false;
        showClusterModal = false;
        handleOpenSettings("resources");
      } else if (action === "settings") {
        showBootUsbModal = false;
        showModelsModal = false;
        showTourModal = false;
        showAboutModal = false;
        showJoinModal = false;
        showPeersModal = false;
        showClusterModal = false;
        handleOpenSettings("general");
      } else if (action === "create_boot_usb") {
        showSettingsModal = false;
        showModelsModal = false;
        showTourModal = false;
        showAboutModal = false;
        showJoinModal = false;
        showPeersModal = false;
        showClusterModal = false;
        showBootUsbModal = true;
      } else if (action === "about") {
        showBootUsbModal = false;
        showModelsModal = false;
        showTourModal = false;
        showJoinModal = false;
        showPeersModal = false;
        showClusterModal = false;
        if (overview) {
          handleOpenSettings("about");
        } else {
          showAboutModal = true;
        }
      }
    });
  });

  onDestroy(() => {
    if (pollTimer) clearInterval(pollTimer);
    if (servingPollTimer) clearInterval(servingPollTimer);
    if (bootPollTimer) clearInterval(bootPollTimer);
    if (bootGraceTimer) clearTimeout(bootGraceTimer);
    if (joinToastTimer) clearTimeout(joinToastTimer);
    joinRun += 1;
    if (unlistenBootStage) unlistenBootStage();
    if (unlistenDeepLink) unlistenDeepLink();
    if (unlistenPopoverAction) unlistenPopoverAction();
    if (unlistenMonitorPanel) unlistenMonitorPanel();
  });

  function handleWindowPointerDown(event: MouseEvent) {
    if (!showAppMenu) return;
    const target = event.target as Node | null;
    if (appMenuEl && target && appMenuEl.contains(target)) return;
    showAppMenu = false;
  }

  function handleGlobalKeydown(event: KeyboardEvent) {
    if (event.key !== "Escape") return;
    if (showAppMenu) {
      event.preventDefault();
      showAppMenu = false;
    } else if (sasSession) {
      // The pairing sheet stacks above the Share / Join modals.
      event.preventDefault();
      if (!sasBusy) void handleSasCancel();
    } else if (pendingProvideModel && !busy) {
      event.preventDefault();
      pendingProvideModel = null;
    } else if (pendingStarterSetup && starterBusy === null) {
      event.preventDefault();
      pendingStarterSetup = null;
    } else if (showInviteModal) {
      // The invite modals stack above every other sheet, so they close first.
      event.preventDefault();
      closeInviteModal();
    } else if (showJoinModal) {
      event.preventDefault();
      closeJoinModal();
    } else if (showTourModal) {
      event.preventDefault();
      showTourModal = false;
    } else if (showAboutModal) {
      event.preventDefault();
      showAboutModal = false;
    } else if (showSettingsModal) {
      event.preventDefault();
      showSettingsModal = false;
    } else if (showClusterModal) {
      event.preventDefault();
      handleCloseCluster();
    } else if (showPeersModal) {
      event.preventDefault();
      showPeersModal = false;
    } else if (showModelsModal) {
      event.preventDefault();
      showModelsModal = false;
    } else if (showAdjustOnboarding) {
      event.preventDefault();
      showAdjustOnboarding = false;
    }
  }

  interface PoolFitBadge {
    label: string;
    tone: "local" | "sharded" | "needs_memory";
  }

  function formatPoolMemory(bytes: number): string {
    if (!Number.isFinite(bytes) || bytes <= 0) return "0 GB";
    const gb = bytes / GIB_BYTES;
    if (gb >= 10) return `${Math.round(gb)} GB`;
    if (gb >= 1) return `${Math.round(gb * 10) / 10} GB`;
    return formatBytes(bytes);
  }

  function formatBackendShort(backend?: string | null): string {
    if (!backend) return "";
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

  function modelFitsInPool(model: ModelEntry): boolean {
    if (typeof model.fits_pool === "boolean") return model.fits_pool;
    if (model.pool_mode === "local" || model.pool_mode === "sharded") return true;
    if (model.pool_mode === "needs_memory") return false;
    return Boolean(model.fits_local ?? model.fits_hardware);
  }

  function modelPoolBadge(model: ModelEntry): PoolFitBadge | null {
    if (!model.on_device) {
      return model.can_request ? { label: "Ready · Circle", tone: "sharded" } : null;
    }
    if (model.pool_mode === "sharded") {
      const hasSlices =
        typeof model.online_slices === "number" &&
        typeof model.required_slices === "number" &&
        model.required_slices > 0;
      return {
        label: hasSlices
          ? `Ready · Sharded (${model.online_slices}/${model.required_slices})`
          : "Ready · Sharded",
        tone: "sharded",
      };
    }
    if (model.pool_mode === "local") {
      return { label: "Ready · Local", tone: "local" };
    }
    if (model.pool_mode === "needs_memory") {
      const shortfall = model.shortfall_bytes ?? 0;
      const hasSlices =
        typeof model.online_slices === "number" &&
        typeof model.required_slices === "number" &&
        model.required_slices > 0;
      const sliceSuffix = hasSlices ? ` (${model.online_slices}/${model.required_slices})` : "";
      return {
        label:
          shortfall > 0
            ? `Needs +${formatPoolMemory(shortfall)}${sliceSuffix}`
            : `Needs memory${sliceSuffix}`,
        tone: "needs_memory",
      };
    }
    if (model.fits_pool === true && model.fits_local === false) {
      return { label: "Ready · Sharded", tone: "sharded" };
    }
    if (model.fits_local === true || model.fits_hardware) {
      return { label: "Ready · Local", tone: "local" };
    }
    if (model.size_bytes > 0 && model.fits_pool === false) {
      return { label: "Needs memory", tone: "needs_memory" };
    }
    return null;
  }

  function poolPathIndicator(
    pool: ClusterPoolSummary,
    activePath?: string | null,
  ): { label: string; tone: "lan" | "direct" | "relayed" | "paused" | "local" } {
    const helpers = pool.online_helpers ?? [];
    if (
      helpers.some(
        (h) =>
          h.state === "paused_relayed" ||
          h.state === "paused_on_relay" ||
          (pool.pause_on_relayed && h.path === "relayed"),
      )
    ) {
      return { label: "Paused on Relay", tone: "paused" };
    }
    if (helpers.some((h) => h.path === "relayed")) {
      return { label: "Relayed", tone: "relayed" };
    }
    if (helpers.some((h) => h.path === "dcutr")) {
      return { label: "Direct", tone: "direct" };
    }
    if (helpers.some((h) => h.path === "direct" || h.path === "lan")) {
      return { label: "LAN", tone: "lan" };
    }
    if (activePath === "relayed") {
      return pool.pause_on_relayed && pool.cluster_enabled
        ? { label: "Paused on Relay", tone: "paused" }
        : { label: "Relayed", tone: "relayed" };
    }
    if (activePath === "dcutr") {
      return { label: "Direct", tone: "direct" };
    }
    if (activePath === "direct") {
      return { label: "LAN", tone: "lan" };
    }
    return { label: "Local", tone: "local" };
  }

  interface PoolBarSegment {
    key: string;
    label: string;
    bytes: number;
    backend: string;
    paused: boolean;
    variant: "local" | "helper-a" | "helper-b" | "helper-c";
  }

  function buildPoolSegments(pool: ClusterPoolSummary): PoolBarSegment[] {
    const segments: PoolBarSegment[] = [];
    if (pool.local_usable_bytes > 0) {
      segments.push({
        key: "local",
        label: "This Device",
        bytes: pool.local_usable_bytes,
        backend: formatBackendShort(pool.local_backend),
        paused: false,
        variant: "local",
      });
    }
    const labels = overview?.status.peer_labels ?? {};
    const variants: Array<"helper-a" | "helper-b" | "helper-c"> = [
      "helper-a",
      "helper-b",
      "helper-c",
    ];
    (pool.online_helpers ?? []).forEach((h, idx) => {
      const paused =
        h.state === "paused_relayed" ||
        h.state === "paused_on_relay" ||
        (pool.pause_on_relayed && h.path === "relayed");
      if (h.usable_bytes <= 0 && !paused) return;
      segments.push({
        key: h.peer_id || `${h.label}-${idx}`,
        label: (h.peer_id && labels[h.peer_id]) || h.label || `Helper ${idx + 1}`,
        bytes: h.usable_bytes,
        backend: formatBackendShort(h.backend),
        paused,
        variant: variants[idx % variants.length],
      });
    });
    return segments;
  }

  function poolBreakdownText(segments: PoolBarSegment[]): string {
    if (segments.length === 0) return "No GPU capacity reported";
    return segments
      .map((seg) => `${seg.label} ${formatPoolMemory(seg.bytes)}${seg.paused ? " (paused)" : ""}`)
      .join(" + ");
  }

  let filteredModels = $derived.by(() => {
    const list = overview?.models ?? [];
    const q = search.trim().toLowerCase();
    return list.filter((m) => {
      if (filter === "local" && !m.on_device) return false;
      if (filter === "sharing" && !m.providing) return false;
      if (filter === "fits_pool" && !modelFitsInPool(m)) return false;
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

  let savingKeepWarm = $state<string | null>(null);

  async function handleToggleKeepWarm(model: ModelEntry, pinned: boolean) {
    if (savingKeepWarm || busy) return;
    savingKeepWarm = model.name;
    errorBanner = null;
    try {
      // Pin by content address when known, so a renamed alias keeps its pin.
      const res = await lucidApi.setClusterModelPin(model.cid ?? model.name, pinned);
      await refresh(true);
      if (res.pinned !== pinned) {
        errorBanner = `Could not ${pinned ? "enable" : "disable"} Keep Warm for ${model.name}.`;
      } else {
        showToast(pinned ? `Keeping ${model.name} warm` : `${model.name} will unload when idle`);
      }
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      savingKeepWarm = null;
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

  async function handlePurgeModelCache(model: ModelEntry) {
    try {
      busy = true;
      errorBanner = null;
      const res = await lucidApi.setProvidePermission(
        model.name,
        false,
        false,
        false,
        model.local_path,
        true
      );
      await refresh();
      const freed = res.purged_bytes ?? 0;
      showToast(
        freed > 0
          ? `Removed ${model.name} from LUCID cache (freed ${formatBytes(freed)}). Original file untouched.`
          : `Removed ${model.name} from LUCID.`
      );
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  let lumenOnboardProbed = $state(false);
  $effect(() => {
    if (showOnboarding && !overview?.status.tor_socks5_active && !lumenOnboardProbed) {
      lumenOnboardProbed = true;
      void refreshLumenStatus();
    }
  });

  // Curated one-click starter text + vision models (verified by lucidd).
  let starterStatus = $state<StarterModelsStatus | null>(null);
  let starterBusy = $state<string | null>(null);
  let starterError = $state<string | null>(null);
  let starterExpanded = $state<boolean | null>(null);
  let starterProbed = $state(false);
  // Restarting the engine for a starter needs explicit consent, as providing does.
  let pendingStarterSetup = $state<StarterModelItem | null>(null);
  let starterPollInFlight = false;
  // Responses apply in request order, so a slow reply never rolls the UI back
  // to an older state or replays a completion.
  let starterRequestSeq = 0;
  let starterAppliedSeq = 0;
  // Starters the user downloaded or set up this session; announced once ready.
  const starterAwaitingReady = new Set<string>();
  let starterDownload = $derived(starterStatus?.download ?? null);
  let starterDownloadActive = $derived(starterDownload?.state === "downloading");
  let starterLoading = $derived(
    (starterStatus?.models ?? []).some((m) => m.setup === "loading"),
  );
  let recommendedStarter = $derived(
    starterStatus?.models.find((m) => m.id === starterStatus?.recommended_id) ?? null,
  );
  // Welcome card: an in-flight/failed download, then one awaiting setup, then the pick.
  let heroStarter = $derived.by(() => {
    const models = starterStatus?.models ?? [];
    const active = starterDownload
      ? models.find((m) => m.id === starterDownload?.id)
      : undefined;
    return active ?? models.find((m) => m.installed && m.setup !== "ready") ?? recommendedStarter;
  });
  let starterInstalledCount = $derived(
    (starterStatus?.models ?? []).filter((m) => m.installed).length,
  );
  // Expanded by default until this device has a local model of its own.
  let starterSectionOpen = $derived(
    starterExpanded ?? !(overview?.models ?? []).some((m) => m.on_device),
  );

  $effect(() => {
    if (overview && !overview.status.tor_socks5_active && !starterProbed) {
      starterProbed = true;
      void refreshStarterModels();
    }
  });

  $effect(() => {
    // Fast while bytes move; slower while the engine verifies a saved model.
    if (!starterDownloadActive && !starterLoading) return;
    const timer = setInterval(
      () => void pollStarterModels(),
      starterDownloadActive ? 750 : 3000,
    );
    return () => clearInterval(timer);
  });

  async function loadStarterStatus(request: () => Promise<StarterModelsStatus>) {
    const seq = ++starterRequestSeq;
    const next = await request();
    if (seq < starterAppliedSeq) return;
    starterAppliedSeq = seq;
    applyStarterStatus(next);
  }

  // Every status (poll, refresh or action reply) passes through here, so a
  // finished download or a newly loaded model is noticed exactly once.
  function applyStarterStatus(next: StarterModelsStatus) {
    const previous = starterStatus;
    starterStatus = next;
    if (!previous) return;
    const finished =
      previous.download?.state === "downloading" && next.download?.state !== "downloading"
        ? previous.download
        : null;
    if (finished && next.download?.state !== "error") {
      const item = next.models.find((m) => m.id === finished.id);
      if (item?.setup === "restart") {
        showToast(`${item.name} is downloaded and verified. Choose Finish Setup to load it.`);
      }
    }
    let becameReady = false;
    for (const item of next.models) {
      const before = previous.models.find((m) => m.id === item.id);
      if (item.setup !== "ready" || !before || before.setup === "ready") continue;
      becameReady = true;
      if (starterAwaitingReady.delete(item.id)) {
        showToast(`${item.name} is verified and ready to chat`);
      }
    }
    if (becameReady) void handleReloadModels(true);
  }

  async function refreshStarterModels() {
    if (overview?.status.tor_socks5_active) return;
    try {
      await loadStarterStatus(() => lucidApi.getStarterModels());
      starterError = null;
    } catch (err) {
      starterError = err instanceof Error ? err.message : String(err);
    }
  }

  async function pollStarterModels() {
    if (starterPollInFlight || overview?.status.tor_socks5_active) return;
    starterPollInFlight = true;
    try {
      await loadStarterStatus(() => lucidApi.getStarterModels());
    } catch {
      // Transient while the engine restarts; the next tick retries.
    } finally {
      starterPollInFlight = false;
    }
  }

  // Also finishes a `needs_register` model: lucidd re-verifies the files
  // already on disk and registers them without touching the network.
  async function handleStarterDownload(item: StarterModelItem, verifyOnly = false) {
    starterBusy = `download:${item.id}`;
    starterError = null;
    starterAwaitingReady.add(item.id);
    try {
      await loadStarterStatus(() => lucidApi.downloadStarterModel(item.id, verifyOnly));
    } catch (err) {
      starterAwaitingReady.delete(item.id);
      starterError = err instanceof Error ? err.message : String(err);
    } finally {
      starterBusy = null;
    }
  }

  async function handleStarterCancel() {
    starterBusy = "cancel";
    starterError = null;
    try {
      await loadStarterStatus(() => lucidApi.cancelStarterModelDownload());
      showToast("Starter model download cancelled");
    } catch (err) {
      starterError = err instanceof Error ? err.message : String(err);
    } finally {
      starterBusy = null;
    }
  }

  async function handleStarterRemove(item: StarterModelItem) {
    starterBusy = `remove:${item.id}`;
    starterError = null;
    starterAwaitingReady.delete(item.id);
    try {
      await loadStarterStatus(() => lucidApi.removeStarterModel(item.id));
      await handleReloadModels(true);
      showToast(`Removed ${item.name}`);
    } catch (err) {
      starterError = err instanceof Error ? err.message : String(err);
    } finally {
      starterBusy = null;
    }
  }

  async function updateRuntime() {
    if (busy || runtimeBusy || overview?.status.tor_socks5_active || !overview?.probe?.runtime.update_available) return;
    busy = true;
    runtimeBusy = true;
    errorBanner = null;
    try {
      await lucidApi.setupRuntime("download_pinned", true);
      await refresh();
      showToast("Runtime updated. Restart the engine to use the new version (update cluster helpers too to keep sharding together).");
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      runtimeBusy = false;
      busy = false;
    }
  }

  // Runs only from the consent dialog: a consume-only node loads a saved
  // starter after the engine restarts with the pinned llama.cpp runtime
  // (installed first if needed, as when providing).
  async function finishStarterSetup(item: StarterModelItem) {
    starterBusy = `finish:${item.id}`;
    starterError = null;
    try {
      const runtime = overview?.probe?.runtime.status;
      if (runtime && runtime !== "ready") {
        runtimeBusy = true;
        await lucidApi.setupRuntime(
          runtime === "detected_unpinned" ? "pin_detected" : "download_pinned",
          true,
        );
        runtimeBusy = false;
      }
      starterAwaitingReady.add(item.id);
      overview = await lucidApi.restartDaemon();
      pendingStarterSetup = null;
      // The engine now verifies it ("loading"); polling announces "ready".
      await loadStarterStatus(() => lucidApi.getStarterModels());
      if (starterStatus?.models.find((m) => m.id === item.id)?.setup === "restart") {
        starterAwaitingReady.delete(item.id);
        starterError = `LUCID restarted, but its local llama.cpp engine did not start, so ${item.name} could not load.`;
      }
    } catch (err) {
      starterError = err instanceof Error ? err.message : String(err);
    } finally {
      starterBusy = null;
      runtimeBusy = false;
    }
  }

  function starterProgressPct(item: StarterModelItem): number {
    const dl = starterDownload;
    if (!dl || dl.id !== item.id || dl.total_bytes <= 0) return 0;
    return Math.min(100, Math.round((dl.downloaded_bytes / dl.total_bytes) * 100));
  }

  async function handleCompleteOnboarding(args: {
    sharing_enabled: boolean;
    memory_budget_bytes: number | null;
    disk_budget_bytes: number | null;
    device_name: string | null;
    open_pairing?: boolean;
    install_image_runtime?: boolean;
    public_consume_enabled?: boolean;
  }) {
    if (busy) return;
    try {
      busy = true;
      errorBanner = null;
      const status = await lucidApi.completeOnboarding({
        sharing_enabled: args.sharing_enabled,
        memory_budget_bytes: args.memory_budget_bytes,
        disk_budget_bytes: args.disk_budget_bytes,
        device_name: args.device_name,
        public_consume_enabled: args.public_consume_enabled,
      });
      overview = status;
      showAdjustOnboarding = false;
      let imageRuntimeInstalled = false;
      let imageRuntimeFailed = false;
      if (args.install_image_runtime && !overview?.status.tor_socks5_active) {
        try {
          const nextLumen = await lumenApi.installRuntime();
          handleLumenStatusUpdate(nextLumen);
          imageRuntimeInstalled = true;
        } catch {
          imageRuntimeFailed = true;
        }
      }
      if (args.open_pairing) {
        openJoinModal();
      }
      showToast(
        showSettingsModal
          ? args.sharing_enabled
            ? "Saved memory & disk limits"
            : "Saved — switched to Client Mode"
          : args.public_consume_enabled
            ? "Connecting to the Public Community Pool…"
            : imageRuntimeInstalled
              ? "LUCID is ready with local image generation"
              : imageRuntimeFailed
                ? "LUCID is ready — retry Image Runtime in Settings → Images"
                : args.sharing_enabled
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

  async function handleChooseModelStorageDir() {
    changingModelStorage = true;
    modelStorageError = null;
    try {
      const updated = await lucidApi.chooseModelStorageDir();
      if (updated) {
        overview = updated;
        showToast("Model storage location updated");
      }
    } catch (err) {
      modelStorageError = err instanceof Error ? err.message : String(err);
    } finally {
      changingModelStorage = false;
    }
  }

  async function handleResetModelStorageDir() {
    changingModelStorage = true;
    modelStorageError = null;
    try {
      overview = await lucidApi.resetModelStorageDir();
      showToast("Model storage reset to default folder");
    } catch (err) {
      modelStorageError = err instanceof Error ? err.message : String(err);
    } finally {
      changingModelStorage = false;
    }
  }

  /** Mint a link for `mutual` and remember which joins already existed. */
  async function mintInvite(mutual: boolean): Promise<InviteResponse> {
    const seq = ++inviteMintSeq;
    inviteMinting = true;
    try {
      const invite = await lucidApi.createInvite(1800, mutual);
      if (seq === inviteMintSeq) {
        activeInvite = invite;
        inviteMutual = mutual;
        inviteLinkMutual = mutual;
        inviteError = null;
        inviteBaselineKeys = (overview?.recent_joins ?? []).map(recentJoinKey);
      }
      return invite;
    } finally {
      if (seq === inviteMintSeq) inviteMinting = false;
    }
  }

  async function handleCreateInvite(mutual = true) {
    try {
      busy = true;
      errorBanner = null;
      inviteError = null;
      await mintInvite(mutual);
      shareMode = "link";
      showInviteModal = true;
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function handleInviteRoleChange(mutual: boolean) {
    if (shareMode === "code") {
      if (pairCodeBusy || (mutual === inviteMutual && pairCode)) return;
      await mintPairCode(mutual);
      return;
    }
    if (shareMode === "nearby") {
      // Used by the next Pair.
      inviteMutual = mutual;
      return;
    }
    if (inviteMinting) return;
    if (mutual === inviteLinkMutual && activeInvite) {
      inviteMutual = mutual;
      return;
    }
    try {
      await mintInvite(mutual);
    } catch (err) {
      inviteError = err instanceof Error ? err.message : String(err);
    }
  }

  /** Switch the Share modal's mode; each mode then shows an invite for the selected role. */
  function selectShareMode(mode: ShareMode) {
    if (mode === shareMode) return;
    shareMode = mode;
    if (mode === "code") {
      const live = pairCode !== null && !pairCodeGone && !isPairSessionTerminal(pairCode.state);
      // A code still live keeps running across tab switches; a finished one stays on screen.
      if (!pairCode || (live && pairCode.mutual_requested !== inviteMutual)) void mintPairCode(inviteMutual);
    } else if (mode === "link" && (!activeInvite || inviteLinkMutual !== inviteMutual)) {
      void syncInviteLink();
    }
  }

  /** Mint a link for the selected role; if that fails, show the role the current link has. */
  async function syncInviteLink() {
    if (inviteMinting) return;
    try {
      await mintInvite(inviteMutual);
    } catch (err) {
      inviteError = err instanceof Error ? err.message : String(err);
      if (activeInvite) inviteMutual = inviteLinkMutual;
    }
  }

  /** Make a spoken code for `mutual`, retiring the one still live. */
  async function mintPairCode(mutual: boolean) {
    const seq = ++pairCodeSeq;
    const previous = pairCode;
    pairCodeBusy = true;
    pairCodeError = null;
    try {
      if (previous && !pairCodeGone && !isPairSessionTerminal(previous.state)) {
        // Fails only when lucidd no longer holds that code (used up or unreachable),
        // so a new code is safe to request either way.
        await lucidApi.cancelPair(previous.session_id).catch(() => undefined);
      }
      if (seq === pairCodeSeq) {
        pairCode = null;
        pairCodeGone = false;
      }
      const session = await lucidApi.createPairCode(mutual);
      if (seq !== pairCodeSeq) {
        // The modal closed or another code was requested meanwhile: retire this one.
        void lucidApi.cancelPair(session.session_id).catch(() => undefined);
        return;
      }
      pairCode = session;
      pairCodeSince = pairPollIssued;
      pairCodeGone = false;
      inviteMutual = mutual;
    } catch (err) {
      if (seq === pairCodeSeq) pairCodeError = err instanceof Error ? err.message : String(err);
    } finally {
      if (seq === pairCodeSeq) pairCodeBusy = false;
    }
  }

  /** Cancel a code nobody used yet; a finished one needs nothing. */
  function retirePairCode() {
    pairCodeSeq += 1;
    const code = pairCode;
    pairCode = null;
    pairCodeGone = false;
    pairCodeError = null;
    pairCodeBusy = false;
    if (code && !isPairSessionTerminal(code.state)) {
      lucidApi.cancelPair(code.session_id).catch((err) => {
        errorBanner = `Could not cancel the spoken code (${err instanceof Error ? err.message : String(err)}). It stops working by itself within 5 minutes.`;
      });
    }
  }

  async function handleNearbyPair(peer: NearbyPeer, mutual: boolean) {
    if (nearbyPairingPeerId || sasSession) return;
    nearbyPairingPeerId = peer.peer_id;
    nearbyError = null;
    try {
      const session = await lucidApi.startNearbyPair(peer.peer_id, mutual);
      showSasSheet(session);
    } catch (err) {
      nearbyError = err instanceof Error ? err.message : String(err);
    } finally {
      nearbyPairingPeerId = null;
    }
  }

  function showSasSheet(session: PairSessionInfo) {
    sasSession = session;
    sasSince = pairPollIssued;
    sasGone = false;
    // An inbound request starts as One-Way Guest: the responder opts in to sharing back.
    sasAcceptMutual = sasShareBackDefault(session);
    sasBusy = false;
    sasError = null;
  }

  function closeSasSheet() {
    if (sasSession) sasHandled.add(sasSession.session_id);
    sasSession = null;
    sasGone = false;
    sasBusy = false;
    sasError = null;
  }

  function finishSasPairing(session: PairSessionInfo) {
    announcePairedPeer(session.peer_id);
    closeSasSheet();
    void refresh(true);
    showToast(
      session.mutual_granted ? "Paired via Wi-Fi — Mutual Circle active" : "Paired via Wi-Fi — One-Way Guest",
    );
    // Pairing from Join a Circle is the join itself.
    if (showJoinModal && !joinBusy && joinPhase !== "connected") closeJoinModal();
  }

  /** Approve (codes match) or reject the 6-digit code on screen. */
  async function handleSasDecision(approve: boolean) {
    const session = sasSession;
    if (!session || sasBusy) return;
    // The initiator chose the role when it pressed Pair; the responder opts in.
    const acceptMutual = approve && sasAcceptsMutual(session, sasAcceptMutual, clientOnlyMode);
    sasBusy = true;
    sasError = null;
    try {
      const next = await lucidApi.confirmPair(session.session_id, approve, acceptMutual);
      if (sasSession?.session_id !== session.session_id) return;
      if (!approve) {
        closeSasSheet();
        return;
      }
      sasSession = next;
      if (next.state === "completed") finishSasPairing(next);
    } catch (err) {
      if (sasSession?.session_id === session.session_id) {
        sasError = err instanceof Error ? err.message : String(err);
      }
    } finally {
      if (sasSession?.session_id === session.session_id) sasBusy = false;
    }
  }

  /** Cancel the pairing on screen; the sheet stays until lucidd confirms, so a cancel can't silently lose. */
  async function handleSasCancel() {
    const session = sasSession;
    if (!session || sasBusy) return;
    if (sasGone || isPairSessionTerminal(session.state)) {
      closeSasSheet();
      return;
    }
    if (session.state === "awaiting_confirm") {
      await handleSasDecision(false);
      return;
    }
    sasBusy = true;
    sasError = null;
    try {
      await lucidApi.cancelPair(session.session_id);
      if (sasSession?.session_id === session.session_id) closeSasSheet();
    } catch (err) {
      if (sasSession?.session_id === session.session_id) {
        sasError = err instanceof Error ? err.message : String(err);
        sasBusy = false;
      }
    }
  }

  /** A fresh link of the same role: after one is used up, or once it expires. */
  async function handleRefreshInvite() {
    if (inviteMinting) return;
    try {
      await mintInvite(inviteMutual);
    } catch (err) {
      inviteError = err instanceof Error ? err.message : String(err);
    }
  }

  function joinStepState(step: number): "done" | "active" | "pending" | "failed" {
    if (joinPhase === "failed") {
      if (step < joinFailedStep) return "done";
      return step === joinFailedStep ? "failed" : "pending";
    }
    const current =
      joinPhase === "verifying" ? 0 : joinPhase === "connecting" ? 1 : joinPhase === "connected" ? 3 : -1;
    if (step < current) return "done";
    return step === current ? "active" : "pending";
  }

  /** One-way peer: share a Mutual Circle invite back, on top of whatever is open. */
  function handleSendReturnInvite() {
    void handleCreateInvite(true);
  }

  /** Closing retires an unused spoken code; Nearby stops advertising once nothing wants it. */
  function closeInviteModal() {
    showInviteModal = false;
    inviteError = null;
    inviteBaselineKeys = null;
    retirePairCode();
    nearby = null;
    nearbyError = null;
  }

  function resetJoinFlow() {
    joinRun += 1;
    joinPhase = "idle";
    joinError = null;
    joinFailedStep = 0;
  }

  function openJoinModal(prefill?: string) {
    if (!joinBusy) {
      if (typeof prefill === "string") joinInput = prefill;
      if (joinPhase !== "connected") {
        joinPhase = "idle";
        joinError = null;
      }
    }
    showJoinModal = true;
  }

  /** Closing never cancels a join in progress: it finishes in the background and toasts. */
  function closeJoinModal() {
    if (joinPhase === "connected") {
      completeJoin(joinRun);
      return;
    }
    showJoinModal = false;
    if (!joinBusy) {
      joinPhase = "idle";
      joinError = null;
    }
  }

  function failJoin(step: number, message: string) {
    joinFailedStep = step;
    joinPhase = "failed";
    joinError = message;
    if (!showJoinModal) errorBanner = `Could not join the Circle: ${message}`;
  }

  async function handleJoinInvite() {
    if (joinInputKind === "spoken_code") {
      await handleJoinPairCode();
      return;
    }
    const invitation = joinInviteLink;
    if (!invitation || joinBusy) return;
    const run = ++joinRun;
    joinRunKind = "invite_link";
    const sawPreview = joinInspectionFor === invitation && joinInspection !== null;
    showJoinModal = true;
    joinError = null;
    joinFailedStep = 0;
    joinPhase = "verifying";
    try {
      let inspection = joinInspectionFor === invitation ? joinInspection : null;
      if (!inspection && !(joinInspectionFor === invitation && joinInspectError)) {
        inspection = await runInviteInspection(invitation, ++inspectSeq);
        if (run !== joinRun) return;
      }
      if (inspection && !inspection.valid) {
        failJoin(0, inspection.error?.trim() || "This invite isn't valid. Ask for a new one.");
        return;
      }
      const canShareBack = Boolean(inspection?.mutual) && !clientOnlyMode;
      if (canShareBack && !sawPreview) {
        // The joiner must see the share-back choice before a mutual join.
        joinPhase = "idle";
        return;
      }
      const acceptMutual = canShareBack && joinShareBack;
      joinAcceptedMutual = acceptMutual;
      joinFailedStep = 1;
      joinPhase = "connecting";
      const status = await lucidApi.joinInvite(invitation, acceptMutual);
      if (run !== joinRun) return;
      await settleEnrollment(run, status);
    } catch (err) {
      if (run !== joinRun) return;
      failJoin(joinFailedStep, err instanceof Error ? err.message : String(err));
    }
  }

  /** Poll overview (fetched after the join) until enrollment is authorized or failed. */
  async function settleEnrollment(run: number, initial: EnrollmentStatus) {
    let status: EnrollmentStatus | null = initial;
    const started = Date.now();
    while (run === joinRun) {
      if (status?.state === "authorized") {
        joinPhase = "connected";
        if (showJoinModal) {
          setTimeout(() => completeJoin(run), 1800);
        } else {
          completeJoin(run);
        }
        return;
      }
      if (status?.state === "failed") {
        failJoin(1, status.message?.trim() || "The Circle did not approve this device.");
        return;
      }
      if (Date.now() - started > JOIN_UI_DEADLINE_MS) {
        failJoin(1, "Still not connected. The invite may have expired: ask for a new one and retry.");
        return;
      }
      await new Promise((resolve) => setTimeout(resolve, JOIN_POLL_MS));
      if (run !== joinRun) return;
      const data = await refresh(true);
      if (data) status = data.status.enrollment;
    }
  }

  /** Pair with a spoken code; lucidd runs the PAKE (CPace) handshake with the inviter. */
  async function handleJoinPairCode() {
    const code = joinSpokenCode;
    if (!code || joinBusy) return;
    if (!showJoinModal) {
      // The joiner sees the share-back choice before pairing.
      openJoinModal();
      return;
    }
    const run = ++joinRun;
    joinRunKind = "spoken_code";
    const acceptMutual = joinCodeShareBack && !clientOnlyMode;
    joinAcceptedMutual = false;
    joinError = null;
    joinFailedStep = 0;
    joinPhase = "verifying";
    try {
      const session = await lucidApi.joinPairCode(code, acceptMutual);
      if (run !== joinRun) return;
      joinFailedStep = 1;
      joinPhase = "connecting";
      await settlePairJoin(run, session);
    } catch (err) {
      if (run !== joinRun) return;
      failJoin(joinFailedStep, err instanceof Error ? err.message : String(err));
    }
  }

  /** Poll get_pending_pairs until the spoken-code pairing completes, fails or runs out of time. */
  async function settlePairJoin(run: number, initial: PairSessionInfo) {
    let session = initial;
    const deadlineMs = Math.min(Date.now() + JOIN_UI_DEADLINE_MS, (session.expires_at + 10) * 1000);
    while (run === joinRun) {
      if (session.state === "completed") {
        joinAcceptedMutual = session.mutual_granted === true;
        joinPhase = "connected";
        void refresh(true);
        if (showJoinModal) {
          setTimeout(() => completeJoin(run), 1800);
        } else {
          completeJoin(run);
        }
        return;
      }
      if (isPairSessionTerminal(session.state)) {
        failJoin(1, pairFailureMessage(session, "joiner"));
        return;
      }
      if (Date.now() > deadlineMs) {
        failJoin(1, "Still not connected. Check the code with the inviter and try again.");
        return;
      }
      await new Promise((resolve) => setTimeout(resolve, JOIN_POLL_MS));
      if (run !== joinRun) return;
      try {
        const latest = findPairSession((await lucidApi.getPendingPairs()).sessions, session.session_id);
        if (run !== joinRun) return;
        if (latest) session = latest;
      } catch {
        // A missed poll is retried next tick; the deadline bounds the wait.
      }
    }
  }

  /** Dismiss the stepper and reveal Chat. */
  function completeJoin(run: number) {
    if (run !== joinRun || joinPhase !== "connected") return;
    const revealChat = showJoinModal;
    const mutual = joinAcceptedMutual;
    resetJoinFlow();
    joinInput = "";
    showJoinModal = false;
    if (revealChat) {
      showSettingsModal = false;
      showModelsModal = false;
      showPeersModal = false;
      showTourModal = false;
      showAboutModal = false;
      if (showClusterModal) handleCloseCluster();
    }
    showToast(mutual ? "Joined — Mutual Circle active" : "Joined Trusted Circle — ready to chat");
    if (!(overview?.models ?? []).some((m) => !m.on_device && m.can_request)) {
      setTimeout(() => {
        void refresh(true);
      }, 1200);
    }
  }

  function publicDonateOffPatch(status: OverviewPayload["status"]) {
    return {
      ...(status.public_donate_enabled ? { public_donate_enabled: false } : {}),
      // Re-enabling donation later never silently resumes cluster sharing,
      ...(status.public_donate_cluster_models ? { public_donate_cluster_models: false } : {}),
      // nor bridged studio sharing.
      ...(status.public_donate_bridged_capabilities
        ? { public_donate_bridged_capabilities: false }
        : {}),
    };
  }

  /** Private: nobody else runs jobs here (Circle and Public Pool both off). */
  async function handleChoosePrivate() {
    if (!overview?.status) return;
    await handleTogglePolicy(
      {
        providing_enabled: false,
        cluster_enabled: false,
        public_donate_enabled: false,
        public_donate_cluster_models: false,
        public_donate_bridged_capabilities: false,
      },
      "Private — only you use this computer",
    );
  }

  /**
   * Trusted Circle: one switch turns providing on. Unset memory/disk budgets stay
   * unset so lucidd applies its safe Auto defaults; the Public Pool is never touched.
   */
  async function handleChooseCircle() {
    const status = overview?.status;
    if (!status || status.providing_enabled) return;
    await handleTogglePolicy(
      {
        providing_enabled: true,
        // Explicitly turning sharing on resumes a manual pause (as the menubar switch does).
        ...(status.policy.manual_pause ? { manual_pause: false } : {}),
      },
      "Trusted Circle sharing on",
    );
  }

  async function handleTogglePublicDonate() {
    const status = overview?.status;
    if (!status) return;
    if (status.public_donate_enabled) {
      await handleTogglePolicy(publicDonateOffPatch(status), "Public pool donation disabled");
    } else {
      await handleTogglePolicy(
        { public_donate_enabled: true },
        "Public pool donation enabled (local & Trusted Circle always take priority)",
      );
    }
  }

  function handleOpenModelsFromSettings() {
    showSettingsModal = false;
    handleOpenModels("text");
  }

  function handleOpenClusterFromSettings() {
    showSettingsModal = false;
    handleOpenCluster();
  }

  async function handleTogglePolicy(
    patch: {
      manual_pause?: boolean;
      auto_pause_on_battery?: boolean;
      thermal_limit_c?: number | null;
      chat_app_url?: string;
      providing_enabled?: boolean;
      cluster_enabled?: boolean;
      public_consume_enabled?: boolean;
      public_consume_apps_enabled?: boolean;
      public_donate_enabled?: boolean;
      public_donate_cluster_models?: boolean;
      public_donate_bridged_capabilities?: boolean;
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

  async function handleOutputTokensChange(tokens: number) {
    pendingOutputTokens = tokens;
    outputTokensError = null;
    try {
      const status = await lucidApi.updateSettings({ chat_max_output_tokens: tokens });
      if (overview) overview = { ...overview, status };
      showToast("Reply length limit updated");
    } catch (err) {
      outputTokensError = err instanceof Error ? err.message : String(err);
      await refresh(true);
    } finally {
      pendingOutputTokens = null;
    }
  }

  async function handleAutoCompactChange(enabled: boolean) {
    pendingAutoCompact = enabled;
    autoCompactError = null;
    try {
      const status = await lucidApi.updateSettings({ chat_auto_compact: enabled });
      if (overview) overview = { ...overview, status };
      showToast(enabled ? "Auto-compact enabled" : "Auto-compact disabled");
    } catch (err) {
      autoCompactError = err instanceof Error ? err.message : String(err);
      await refresh(true);
    } finally {
      pendingAutoCompact = null;
    }
  }

  async function handleChatImageToolChange(enabled: boolean) {
    pendingImageToolEnabled = enabled;
    lumenError = null;
    try {
      const status = await lucidApi.updateSettings({ chat_image_tool_enabled: enabled });
      if (overview) overview = { ...overview, status };
      showToast(enabled ? "Chat image generation enabled" : "Chat image generation disabled");
    } catch (err) {
      lumenError = err instanceof Error ? err.message : String(err);
      await refresh(true);
    } finally {
      pendingImageToolEnabled = null;
    }
  }

  async function handleSidebarOpenChange(open: boolean) {
    pendingSidebarOpen = open;
    try {
      const status = await lucidApi.updateSettings({ chat_sidebar_open: open });
      if (overview) overview = { ...overview, status };
    } catch {
      await refresh(true);
    } finally {
      pendingSidebarOpen = null;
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
      case "in_use":
        return " · in use by another computer";
      default:
        return status ? ` · ${status}` : "";
    }
  }

  async function handleOpenChat(model: ModelEntry) {
    try {
      await lucidApi.openChat(model.name);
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

  async function handleCloseMonitorPanel() {
    monitorPanelOpen = false;
    try {
      await lucidApi.closeMonitorPanel();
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

  async function refreshChatHistoryConfig() {
    try {
      chatHistoryConfig = await chatHistoryApi.getConfig();
    } catch {
      // Advisory; never block Settings.
    }
  }

  async function handleToggleSaveChats(nextEnabled: boolean) {
    if (savingChatHistory || chatHistoryConfig.tor_locked) return;
    savingChatHistory = true;
    try {
      chatHistoryConfig = await chatHistoryApi.setEnabled(nextEnabled);
      historyVersion += 1;
      showToast(nextEnabled ? "Local chat history enabled" : "Local chat history paused");
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      savingChatHistory = false;
    }
  }

  async function handleClearChatHistory() {
    if (savingChatHistory || chatHistoryConfig.tor_locked) return;
    savingChatHistory = true;
    try {
      await chatHistoryApi.clearAll();
      await refreshChatHistoryConfig();
      historyVersion += 1;
      showToast("Saved chat history cleared");
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      savingChatHistory = false;
    }
  }

  function handleOpenTour() {
    tourStep = 0;
    showTourModal = true;
  }

  async function refreshLumenStatus() {
    if (overview?.status.tor_socks5_active) return;
    lumenLoading = true;
    lumenError = null;
    try {
      lumenStatus = await lumenApi.status();
    } catch (err) {
      lumenError = err instanceof Error ? err.message : String(err);
    } finally {
      lumenLoading = false;
    }
  }

  function handleLumenStatusUpdate(next: LumenStatus) {
    lumenStatus = next;
    lumenError = null;
    lumenModalError = "";
    lumenRefreshKey += 1;
  }

  let lastTrackedImageDownload: { id: string; name: string } | null = null;

  $effect(() => {
    const dl = lumenStatus.download;
    if (dl && dl.state === "downloading") {
      lastTrackedImageDownload = { id: dl.id, name: dl.name };
      const timer = setInterval(() => {
        if (overview?.status.tor_socks5_active) return;
        void lumenApi
          .status()
          .then((next) => {
            const wasDownloading = lastTrackedImageDownload;
            handleLumenStatusUpdate(next);
            if (
              wasDownloading &&
              (!next.download || next.download.state !== "downloading")
            ) {
              lastTrackedImageDownload = null;
              if (next.models.some((m) => m.alias === wasDownloading.id)) {
                showToast(`${wasDownloading.name} downloaded and ready`);
              }
            }
          })
          .catch(() => {});
      }, 750);
      return () => clearInterval(timer);
    }
    if (dl && dl.state === "error" && dl.error) {
      lastTrackedImageDownload = null;
    }
  });

  const IMAGE_MODEL_CATALOG: Array<{
    id: string;
    profile: LumenProfile;
    name: string;
    description: string;
    total_bytes: number;
    recommended_vram_gib: number;
    filesHint: string;
  }> = [
    {
      id: "flux3-klein",
      profile: "flux3-klein",
      name: "FLUX.3 Klein",
      description: "Fast 5.6B photorealistic generation & editing model (UD-Q4_K_XL).",
      total_bytes: 6_812_500_724,
      recommended_vram_gib: 12,
      filesHint: "Select GGUF/SafeTensors denoiser, text encoder, and VAE files.",
    },
    {
      id: "qwen-image-2.1-turbo",
      profile: "qwen-image-2.1-turbo",
      name: "Qwen Image 2.1 Turbo",
      description: "Sharp 8-step distilled model with strong text rendering (Q4_K_M).",
      total_bytes: 10_023_774_296,
      recommended_vram_gib: 16,
      filesHint: "Select GGUF/SafeTensors denoiser, text encoder, and VAE files.",
    },
    {
      id: "sd15",
      profile: "sd15",
      name: "Stable Diffusion 1.5",
      description: "Lightweight single-file classic checkpoint for low-memory devices.",
      total_bytes: 4_265_146_304,
      recommended_vram_gib: 8,
      filesHint: "Select one SafeTensors or GGUF checkpoint file.",
    },
  ];

  let curatedImageCatalog = $derived.by(() => {
    if (lumenStatus.catalog && lumenStatus.catalog.length > 0) {
      return lumenStatus.catalog;
    }
    return IMAGE_MODEL_CATALOG.map((item) => ({
      id: item.id,
      name: item.name,
      description: item.description,
      profile: item.profile,
      total_bytes: item.total_bytes,
      file_count: item.profile === "sd15" ? 1 : 3,
      recommended_vram_gib: item.recommended_vram_gib,
      installed: lumenStatus.models.some((m) => m.alias === item.id),
    }));
  });

  let customInstalledImageModels = $derived.by(() => {
    const catalogIds = new Set(curatedImageCatalog.map((c) => c.id));
    return lumenStatus.models.filter((m) => !catalogIds.has(m.alias));
  });

  function formatImageProfileLabel(profile: LumenProfile): string {
    return IMAGE_MODEL_CATALOG.find((item) => item.profile === profile)?.name ?? profile;
  }

  function handleOpenModels(tab: "text" | "images" = "text") {
    modelsTab = overview?.status.tor_socks5_active ? "text" : tab;
    lumenModalError = "";
    showModelsModal = true;
    void handleReloadModels(true);
    if (!overview?.status.tor_socks5_active) {
      void refreshLumenStatus();
      void refreshStarterModels();
    }
  }

  async function handleInstallImageRuntime() {
    lumenModalBusy = "runtime";
    lumenModalError = "";
    try {
      handleLumenStatusUpdate(await lumenApi.installRuntime());
      showToast("Image runtime verified and ready");
    } catch (err) {
      lumenModalError = err instanceof Error ? err.message : String(err);
    } finally {
      lumenModalBusy = null;
    }
  }

  async function handleDownloadImageModel(id: string) {
    lumenModalBusy = `download:${id}`;
    lumenModalError = "";
    try {
      handleLumenStatusUpdate(await lumenApi.downloadModel(id));
    } catch (err) {
      lumenModalError = err instanceof Error ? err.message : String(err);
    } finally {
      lumenModalBusy = null;
    }
  }

  async function handleCancelImageDownload() {
    lumenModalBusy = "cancel-download";
    lumenModalError = "";
    try {
      handleLumenStatusUpdate(await lumenApi.cancelDownload());
      showToast("Image model download cancelled");
    } catch (err) {
      lumenModalError = err instanceof Error ? err.message : String(err);
    } finally {
      lumenModalBusy = null;
    }
  }

  async function handleImportImageModel(profile: LumenProfile) {
    lumenModalBusy = `import:${profile}`;
    lumenModalError = "";
    try {
      const next = await lumenApi.importModel({ profile });
      handleLumenStatusUpdate(next);
      showLocalImageImport = false;
      showToast(`Imported ${formatImageProfileLabel(profile)} model`);
    } catch (err) {
      lumenModalError = err instanceof Error ? err.message : String(err);
    } finally {
      lumenModalBusy = null;
    }
  }

  async function handleRemoveImageModel(alias: string) {
    lumenModalBusy = `remove:${alias}`;
    lumenModalError = "";
    try {
      handleLumenStatusUpdate(await lumenApi.removeModel(alias));
      showToast(`Removed ${alias}`);
    } catch (err) {
      lumenModalError = err instanceof Error ? err.message : String(err);
    } finally {
      lumenModalBusy = null;
    }
  }

  async function handleSaveDeviceName() {
    if (!overview || overview.status.tor_socks5_active) return;
    const trimmed = deviceNameDraft.trim();
    savingDeviceName = true;
    errorBanner = null;
    try {
      const status = await lucidApi.updateSettings({ device_name: trimmed || null });
      if (overview) overview = { ...overview, status };
      deviceNameDraft = (status.device_name ?? overview?.probe?.hardware.device_name ?? "").trim();
      showToast(
        trimmed ? `Saved device name (${trimmed})` : "Reset device name to system default"
      );
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    } finally {
      savingDeviceName = false;
    }
  }

  async function handleOpenAboutLink(
    key: "github" | "donate" | "website",
    fallbackUrl: string,
    label: string
  ) {
    if (overview?.status.tor_socks5_active) {
      await copyText(fallbackUrl, label);
      return;
    }
    try {
      await lucidApi.openAboutLink(key);
    } catch (err) {
      errorBanner = err instanceof Error ? err.message : String(err);
    }
  }

  async function handleAutoSaveResourceBudgets(args: {
    memory_budget_bytes: number | null;
    disk_budget_bytes: number;
  }) {
    if (!overview) return;
    errorBanner = null;
    const sharing = args.memory_budget_bytes !== null && args.memory_budget_bytes > 0;
    const nextStatus = await lucidApi.updateSettings({
      cluster_helper_budget_bytes: sharing ? args.memory_budget_bytes : null,
      disk_budget_bytes: args.disk_budget_bytes,
      ...(sharing
        ? overview.status.providing_enabled
          ? {}
          : { providing_enabled: true }
        : { providing_enabled: false, cluster_enabled: false }),
    });
    overview = { ...overview, status: nextStatus };
    void loadClusterStatus(true);
  }

  function handleOpenSettings(
    tab: SettingsTab = "general"
  ) {
    chatUrlDraft = overview?.status.chat_app_url ?? chatUrlDraft;
    deviceNameDraft = (
      overview?.status.device_name ??
      overview?.probe?.hardware.device_name ??
      ""
    ).trim();
    modelStorageError = null;
    settingsTab = overview?.status.tor_socks5_active && tab === "images" ? "general" : tab;
    showSettingsModal = true;
    void loadClusterStatus(true);
    void refreshChatHistoryConfig();
    if (!overview?.status.tor_socks5_active) {
      void refreshLumenStatus();
    }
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
        const rawSpreadMode =
          response.status.cluster_spread_mode ??
          response.cluster_spread_mode ??
          overview?.pool?.spread_mode ??
          overview?.status.cluster_spread_mode;
        clusterSpreadMode = rawSpreadMode === "spread" ? "spread" : "local_first";
        const rawPauseOnRelayed =
          response.status.cluster_pause_on_relayed ??
          response.cluster_pause_on_relayed ??
          overview?.pool?.pause_on_relayed ??
          overview?.status.cluster_pause_on_relayed;
        clusterPauseOnRelayed = typeof rawPauseOnRelayed === "boolean" ? rawPauseOnRelayed : true;
        const rawExcludeLocal =
          response.status.cluster_exclude_local ??
          response.cluster_exclude_local ??
          overview?.pool?.local_excluded ??
          overview?.status.cluster_exclude_local;
        clusterExcludeLocal = typeof rawExcludeLocal === "boolean" ? rawExcludeLocal : false;
        if (!savingGpuOrder) clusterGpuOrder = response.status.cluster_gpu_order ?? [];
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

  async function handleSpreadModeChange(mode: ClusterSpreadMode) {
    if (mode === clusterSpreadMode || savingClusterPolicy || busy) return;
    const prev = clusterSpreadMode;
    clusterSpreadMode = mode;
    savingClusterPolicy = true;
    clusterError = null;
    try {
      const status = await lucidApi.updateSettings({ cluster_spread_mode: mode });
      if (overview) overview = { ...overview, status };
      await refresh(true);
      if (showClusterModal) await loadClusterStatus();
      showToast(
        mode === "spread"
          ? "Slice distribution set to Spread Across GPUs"
          : "Slice distribution set to Fill in Order",
      );
    } catch (err) {
      clusterSpreadMode = prev;
      if (showClusterModal) {
        clusterError =
          err instanceof Error ? err.message : "Could not update slice distribution mode.";
      }
    } finally {
      savingClusterPolicy = false;
    }
  }

  function gpuName(id: string): string {
    if (id === THIS_DEVICE) {
      return (
        overview?.status.device_name || overview?.probe?.hardware.device_name || "This device"
      );
    }
    return (
      peerLabelsDraft[id]?.trim() ||
      peerMetadataFor(id)?.device_name?.trim() ||
      shortPeerId(id)
    );
  }

  /** Applies at once, without a restart. Quick changes are saved one by one. */
  async function saveGpuOrder(order: string[]) {
    let saved = clusterGpuOrder;
    clusterGpuOrder = order;
    queuedGpuOrder = order;
    if (savingGpuOrder) return;
    savingGpuOrder = true;
    clusterError = null;
    try {
      while (queuedGpuOrder) {
        const next: string[] = queuedGpuOrder;
        queuedGpuOrder = null;
        const status = await lucidApi.updateSettings({ cluster_gpu_order: next });
        saved = next;
        if (overview) overview = { ...overview, status };
      }
    } catch (err) {
      queuedGpuOrder = null;
      clusterGpuOrder = saved;
      gpuOrderAnnouncement = "The GPU order was not saved";
      clusterError = err instanceof Error ? err.message : "Could not save the GPU order.";
    } finally {
      savingGpuOrder = false;
    }
  }

  async function handleMoveGpu(id: string, step: -1 | 1) {
    const next = moveGpu(gpuOrder, id, gpuOrder.indexOf(id) + step);
    if (next === gpuOrder) return;
    const position = next.indexOf(id);
    gpuOrderAnnouncement = `${gpuName(id)} is now ${position + 1} of ${next.length}`;
    void saveGpuOrder(next);
    // The row moved, so keep the keyboard on it.
    await tick();
    const row = document.getElementById(`gpu-order-${id}`);
    const same = row?.querySelector<HTMLButtonElement>(step < 0 ? ".gpu-up" : ".gpu-down");
    const other = row?.querySelector<HTMLButtonElement>(step < 0 ? ".gpu-down" : ".gpu-up");
    (same?.disabled ? other : same)?.focus();
  }

  function handleGpuDragStart(event: DragEvent, id: string) {
    draggedGpu = id;
    if (!event.dataTransfer) return;
    event.dataTransfer.setData("application/x-lucid-gpu", id);
    event.dataTransfer.effectAllowed = "move";
    const row = document.getElementById(`gpu-order-${id}`);
    if (row) event.dataTransfer.setDragImage(row, 12, row.offsetHeight / 2);
  }

  function handleGpuDragOver(event: DragEvent, id: string) {
    if (!draggedGpu) return;
    event.preventDefault();
    if (event.dataTransfer) event.dataTransfer.dropEffect = "move";
    if (id === draggedGpu) return;
    // Swap once the dragged row would end up under the pointer. Any earlier,
    // a taller row would still be there afterwards and swap straight back.
    const box = (event.currentTarget as HTMLElement).getBoundingClientRect();
    const height = document.getElementById(`gpu-order-${draggedGpu}`)?.offsetHeight ?? 0;
    const target = gpuOrder.indexOf(id);
    const movingDown = gpuOrder.indexOf(draggedGpu) < target;
    if (movingDown ? event.clientY >= box.bottom - height : event.clientY <= box.top + height) {
      gpuOrderPreview = moveGpu(gpuOrder, draggedGpu, target);
    }
  }

  function handleGpuDrop(event: DragEvent) {
    if (!draggedGpu) return;
    event.preventDefault();
    const order = gpuOrderPreview;
    handleGpuDragEnd();
    if (order) void saveGpuOrder(order);
  }

  function handleGpuDragEnd() {
    draggedGpu = null;
    gpuOrderPreview = null;
  }

  async function handleTogglePauseOnRelayed(enabled: boolean) {
    if (savingClusterPolicy || busy) return;
    const prev = clusterPauseOnRelayed;
    clusterPauseOnRelayed = enabled;
    savingClusterPolicy = true;
    clusterError = null;
    try {
      const status = await lucidApi.updateSettings({ cluster_pause_on_relayed: enabled });
      if (overview) overview = { ...overview, status };
      await refresh(true);
      if (showClusterModal) await loadClusterStatus();
      showToast(
        enabled
          ? "GPU slicing will pause on cellular & relayed links"
          : "GPU slicing allowed over relayed links",
      );
    } catch (err) {
      clusterPauseOnRelayed = prev;
      if (showClusterModal) {
        clusterError =
          err instanceof Error ? err.message : "Could not update relayed-link guard setting.";
      }
    } finally {
      savingClusterPolicy = false;
    }
  }

  async function handleToggleExcludeLocal(enabled: boolean) {
    if (savingClusterPolicy || busy) return;
    const prev = clusterExcludeLocal;
    clusterExcludeLocal = enabled;
    savingClusterPolicy = true;
    clusterError = null;
    try {
      const status = await lucidApi.updateSettings({ cluster_exclude_local: enabled });
      if (overview) overview = { ...overview, status };
      await refresh(true);
      if (showClusterModal) await loadClusterStatus();
      showToast(
        enabled
          ? "This device is excluded from the GPU pool (helpers only)"
          : "This device rejoined the cluster GPU pool",
      );
    } catch (err) {
      clusterExcludeLocal = prev;
      if (showClusterModal) {
        clusterError =
          err instanceof Error ? err.message : "Could not update local GPU pool exclusion.";
      }
    } finally {
      savingClusterPolicy = false;
    }
  }

  async function handleReloadModels(silent = false) {
    if (reloadingModels) return;
    reloadingModels = true;
    try {
      await lucidApi.refreshProbe();
      await refresh(true);
      if (!silent) {
        const count = overview?.models.length ?? 0;
        showToast(`Models reloaded · ${count} ${count === 1 ? "model" : "models"} found`);
      }
    } catch (err) {
      if (!silent) {
        showToast(err instanceof Error ? err.message : "Could not reload models");
      }
    } finally {
      reloadingModels = false;
    }
  }

  async function handleDiscoverForMe() {
    if (discoveringModels || reloadingModels) return;
    discoveringModels = true;
    autoDiscoverError = null;
    try {
      await lucidApi.updateSettings({ auto_discover_local_models: true });
      await lucidApi.refreshProbe();
      await refresh(true);
      const localCount = (overview?.models ?? []).filter((m) => m.on_device).length;
      const engineCount = overview?.probe?.existing_inference?.detected_engines?.length ?? 0;
      const engineText =
        engineCount > 0
          ? ` across ${engineCount} ${engineCount === 1 ? "engine" : "engines"}`
          : "";
      showToast(
        `Discovered ${localCount} local ${localCount === 1 ? "model" : "models"}${engineText} — click Provide… on any model to share`,
      );
    } catch (err) {
      const msg = err instanceof Error ? err.message : "Could not auto-discover local models";
      autoDiscoverError = msg;
      showToast(msg);
    } finally {
      discoveringModels = false;
    }
  }

  async function handleAutoDiscoverToggle(enabled: boolean) {
    if (pendingAutoDiscover !== null || discoveringModels) return;
    pendingAutoDiscover = enabled;
    autoDiscoverError = null;
    try {
      await lucidApi.updateSettings({ auto_discover_local_models: enabled });
      await lucidApi.refreshProbe();
      await refresh(true);
      showToast(
        enabled
          ? "Extended local engine & model discovery enabled"
          : "Extended local discovery disabled",
      );
    } catch (err) {
      autoDiscoverError =
        err instanceof Error ? err.message : "Could not update auto-discovery setting";
    } finally {
      pendingAutoDiscover = null;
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
      const peers = splitHelpers;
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

  function shortCirclePathLabel(path: string | null | undefined, online: boolean): string {
    if (!online) return "Offline";
    switch ((path ?? "").toLowerCase()) {
      case "direct":
        return "LAN";
      case "dcutr":
        return "Direct";
      case "relayed":
        return "Relayed";
      default:
        return "Online";
    }
  }

  function handleOpenPeers() {
    peerLabelsDraft = { ...(overview?.status.peer_labels ?? {}) };
    peerLabelsError = null;
    showPeersModal = true;
  }

  async function handleSavePeerLabels() {
    try {
      savingPeerLabels = true;
      peerLabelsError = null;
      await lucidApi.updateSettings({ peer_labels: peerLabelsDraft });
      await refresh(true);
      showToast("Saved device names");
    } catch (err) {
      peerLabelsError = err instanceof Error ? err.message : "Could not save device names.";
    } finally {
      savingPeerLabels = false;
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
  let brandStatusTitle = $derived.by(() => {
    if (loading) return "Starting LUCID… — Click for connection summary";
    if (!overview) return "Offline — Click for connection summary";
    const summary = statusPillText(
      overview.status.state,
      overview.status.peer_count,
      overview.status.paused_reason,
      overview.status.authorized_peer_count,
    );
    return `${summary} — Click for connection summary & peers`;
  });
  let footerStatusLabel = $derived.by(() => {
    if (loading) return "Starting…";
    if (!overview) return "Offline";
    if (overview.status.paused_reason) return "Paused";
    if (overview.status.state === "connected") return "Connected";
    return overview.status.state || "Connecting…";
  });

  const TOUR_STEPS = [
    {
      kicker: "Step 1 of 5 · Welcome",
      title: "Private AI you actually own",
      body: "LUCID runs open-weight AI models directly on your own machines and across devices in your Trusted Circle. Conversations stay encrypted end-to-end with Noise transport, signed execution receipts, and zero central servers or telemetry.",
      bullets: [
        "Every reply carries cryptographic provenance showing where it ran.",
        "Works locally on Mac (Apple Silicon), Linux (CUDA), and Windows.",
        "Optional fail-closed Tor SOCKS5 mode keeps traffic strictly private.",
      ],
    },
    {
      kicker: "Step 2 of 5 · Models",
      title: "Bring the models you already have",
      body: "LUCID automatically detects GGUF models from Ollama, LM Studio, and any folder you add—or pulls verified models peer-to-peer from your circle. Only active, ready models appear in your Chat picker.",
      bullets: [
        "Open Models from the ⌄ menu in the upper right anytime.",
        "Toggle Provide to share a model with your Trusted Circle.",
        "Switching models in Chat immediately warms the chosen model on your GPUs.",
      ],
      actionLabel: "Open Models",
      action: "models" as const,
    },
    {
      kicker: "Step 3 of 5 · Trusted Circles & GPU Pooling",
      title: "Pool GPUs across your devices",
      body: "Link your laptop, desktop, or trusted friends with a one-time invite. LUCID automatically pools unified memory and VRAM to split large models across multiple GPUs with zero manual configuration.",
      bullets: [
        "Use Share Invite or Join Invite in the ⌄ menu to pair devices.",
        "Click the green status dot in the bottom-left footer to view or name peers.",
        "Auto-pauses on battery and respects your memory & disk comfort sliders.",
      ],
      actionLabel: "Open Cluster",
      action: "cluster" as const,
    },
    {
      kicker: "Step 4 of 5 · Tools, Skills & Interactive Charts",
      title: "Search, chart, and customize",
      body: "Expand the composer tray (^) beneath the chat box to attach screenshots for Vision models, enable DuckDuckGo web search & fetch, add local folders or MCP servers, and write a persistent System Prompt.",
      bullets: [
        "Type /chart or /diagram to render interactive Chart.js graphs and Mermaid diagrams.",
        "Approve tools once, for this chat, or always for that specific tool.",
        "Every chat automatically knows today’s real local date and timezone.",
      ],
    },
    {
      kicker: "Step 5 of 5 · Live Telemetry & Privacy",
      title: "See every token and layer live",
      body: "Open Activity Monitor from the ⌄ menu to watch live token/sec speed, encrypted GPU layer traffic across your cluster, and receipt verification—all metadata-only, never logging prompts.",
      bullets: [
        "Toggle Local Only in the composer tray to pin a prompt strictly to this device.",
        "Turn on Save chats locally in Settings whenever you want searchable history & folders.",
        "You can revisit this tour anytime from the ⌄ menu.",
      ],
      actionLabel: "Open Monitor",
      action: "monitor" as const,
    },
  ];
</script>

<svelte:window onkeydown={handleGlobalKeydown} onpointerdown={handleWindowPointerDown} />

{#snippet appMenuDropdown()}
  <div class="app-menu-wrap" bind:this={appMenuEl}>
    <button
      type="button"
      class="ghost icon-btn app-menu-trigger"
      class:open={showAppMenu}
      onclick={() => (showAppMenu = !showAppMenu)}
      aria-haspopup="menu"
      aria-expanded={showAppMenu}
      aria-label="Menu"
      title="Menu (Models, Monitor, Cluster, Peers, Invites, Settings, About)"
    >
      <svg class="ui-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
        <path d="m6 9 6 6 6-6" />
      </svg>
      {#if updateCheck?.update_available}
        <span class="menu-badge-dot" aria-hidden="true"></span>
      {/if}
    </button>

    {#if showAppMenu}
      <div class="app-menu-popover" role="menu" aria-label="Application menu">
        {#if !consumerView}
          <button
            type="button"
            class="app-menu-item"
            role="menuitem"
            disabled={!overview}
            onclick={() => {
              showAppMenu = false;
              handleOpenModels("text");
            }}
          >
            <span>Models</span>
            {#if overview && overview.models.length > 0}
              <span class="menu-meta">{overview.models.length}</span>
            {/if}
          </button>
        {/if}
        <button
          type="button"
          class="app-menu-item"
          role="menuitem"
          disabled={!overview}
          onclick={() => {
            showAppMenu = false;
            void handleOpenMonitor();
          }}
        >
          <span>Monitor</span>
          <span class="menu-meta">Activity</span>
        </button>
        {#if !consumerView && !clientOnlyMode}
          <button
            type="button"
            class="app-menu-item"
            role="menuitem"
            disabled={!overview}
            onclick={() => {
              showAppMenu = false;
              void handleOpenCluster();
            }}
          >
            <span>Cluster</span>
            <span class="menu-meta">{overview?.status.cluster_enabled ? "On" : "Off"}</span>
          </button>
        {/if}
        <button
          type="button"
          class="app-menu-item"
          role="menuitem"
          disabled={!overview}
          onclick={() => {
            showAppMenu = false;
            handleOpenPeers();
          }}
        >
          <span>Peers</span>
          {#if overview?.peers}
            <span class="menu-meta">{overview.peers.length}</span>
          {/if}
        </button>

        <div class="app-menu-sep" role="separator"></div>

        {#if !consumerView && !clientOnlyMode}
          <button
            type="button"
            class="app-menu-item"
            role="menuitem"
            disabled={busy || !overview}
            onclick={() => {
              showAppMenu = false;
              void handleCreateInvite();
            }}
          >
            <span>Share Invite</span>
          </button>
        {/if}
        <button
          type="button"
          class="app-menu-item"
          role="menuitem"
          disabled={!overview}
          onclick={() => {
            showAppMenu = false;
            openJoinModal();
          }}
        >
          <span>Join Invite</span>
        </button>

        <div class="app-menu-sep" role="separator"></div>

        <button
          type="button"
          class="app-menu-item"
          role="menuitem"
          onclick={() => {
            showAppMenu = false;
            showBootUsbModal = true;
          }}
        >
          <span>Create Boot Image…</span>
          <span class="menu-meta">USB</span>
        </button>

        <div class="app-menu-sep" role="separator"></div>

        <button
          type="button"
          class="app-menu-item"
          role="menuitem"
          onclick={() => {
            showAppMenu = false;
            handleOpenSettings();
          }}
        >
          <span>Settings…</span>
          {#if updateCheck?.update_available}
            <span class="menu-meta accent">Update</span>
          {/if}
        </button>
        <button
          type="button"
          class="app-menu-item"
          role="menuitem"
          onclick={() => {
            showAppMenu = false;
            handleOpenTour();
          }}
        >
          <span>Take a Tour</span>
        </button>
        <button
          type="button"
          class="app-menu-item"
          role="menuitem"
          onclick={() => {
            showAppMenu = false;
            if (overview) {
              handleOpenSettings("about");
            } else {
              showAboutModal = true;
            }
          }}
        >
          <span>About LUCID</span>
        </button>
      </div>
    {/if}
  </div>
{/snippet}

<div class="shell">
  {#if errorBanner}
    <div class="banner error">
      <span>{errorBanner}</span>
      <button class="ghost" onclick={() => (errorBanner = null)}>Dismiss</button>
    </div>
  {/if}

  {#if toast}
    <div class="toast">{toast}</div>
  {/if}

  {#if joinToast}
    <div class="join-toast" class:mutual={joinToast.mutual} role="status" aria-live="polite">
      <span class="join-toast-icon" aria-hidden="true">
        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
          <path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2" />
          <circle cx="9" cy="7" r="4" />
          <path d="M19 8v6M22 11h-6" />
        </svg>
      </span>
      <span class="join-toast-text">
        <strong>{joinToast.title}</strong>
        <span>{joinToast.detail}</span>
      </span>
      <button
        type="button"
        class="join-toast-action"
        onclick={() => {
          dismissJoinToast();
          handleOpenPeers();
        }}
      >
        View
      </button>
      <button type="button" class="ghost join-toast-close" aria-label="Dismiss" onclick={dismissJoinToast}>
        <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" aria-hidden="true">
          <path d="M5 5l10 10M15 5 5 15" />
        </svg>
      </button>
    </div>
  {/if}

  <!-- Pure full-window Chat workspace (primary experience) -->
  <main class="consumer-stage" class:with-monitor={monitorPanelOpen}>
    {#if chatModels.length > 0 || imageWorkspace}
      <ChatPanel
        models={chatModels}
        {visionModels}
        {publicPoolModels}
        initialModel={chatInitialModel}
        onCopy={copyText}
        onOpenSettings={() => handleOpenSettings("general")}
        onOpenImageSettings={() => handleOpenSettings("images")}
        {lumenToolsEnabled}
        {lumenRefreshKey}
        sidebarOpen={chatSidebarOpen}
        onSidebarOpenChange={handleSidebarOpenChange}
        headerRight={appMenuDropdown}
        {historyVersion}
        bare
        consumerMode={consumerView}
        torActive={Boolean(overview?.status.tor_socks5_active)}
        contextSize={overview?.status.llama_ctx_size}
        outputTokenLimit={overview?.status.chat_max_output_tokens}
        autoCompact={overview?.status.chat_auto_compact ?? true}
      />
    {:else if bootError && !overview}
      <div class="welcome-stage">
        <div class="welcome-topbar">
          {@render appMenuDropdown()}
        </div>
        <div class="consumer-empty">
          <div class="consumer-card welcome-hero-card boot-error-card" role="alert">
            <div class="welcome-logo-tile" aria-hidden="true">
              <img src={lucidLogo} alt="" width="48" height="48" />
            </div>
            <h1>{engineConflict ? "LUCID is Already Running" : "Couldn’t Start Local Engine"}</h1>
            <p class="subtitle">
              {#if engineConflict}
                Another LUCID window or background engine is currently using this device’s identity.
                Switch to the open window, or replace the running engine to continue here.
              {:else}
                {bootError}
              {/if}
            </p>
            <div class="consumer-actions">
              {#if engineConflict}
                <button
                  type="button"
                  class="primary"
                  onclick={handleTakeoverEngine}
                  disabled={replacingEngine || loading}
                >
                  {replacingEngine ? "Replacing Engine…" : "Replace Running Engine"}
                </button>
                <button
                  type="button"
                  onclick={handleRetryBoot}
                  disabled={replacingEngine || loading}
                >
                  Try Again
                </button>
              {:else}
                <button
                  type="button"
                  class="primary"
                  onclick={handleRetryBoot}
                  disabled={loading}
                >
                  Try Again
                </button>
              {/if}
            </div>
          </div>
        </div>
      </div>
    {:else if showBootLoading}
      <div class="welcome-stage">
        <div class="welcome-topbar">
          {@render appMenuDropdown()}
        </div>
        <div class="consumer-empty">
          <div
            class="consumer-card welcome-hero-card boot-progress-card"
            role="status"
            aria-live="polite"
            aria-busy="true"
          >
            <div class="welcome-logo-tile" aria-hidden="true">
              <img src={lucidLogo} alt="" width="48" height="48" />
            </div>
            <h1>Welcome to LUCID</h1>
            <p class="subtitle">
              Private, verifiable AI powered by your own devices and Trusted Circle.
            </p>
            <div class="boot-sequence">
              <div
                class="boot-progress-track"
                role="progressbar"
                aria-valuemin="0"
                aria-valuemax="100"
                aria-valuenow={bootProgress.pct}
                aria-label={bootProgress.label}
              >
                <div class="boot-progress-fill" style={`width: ${bootProgress.pct}%`}></div>
              </div>
              <div class="boot-status-line mono">
                <span class="boot-status-prefix">Loading:</span>
                <span>{bootProgress.label}…</span>
              </div>
              <div class="boot-stepper" aria-hidden="true">
                {#each BOOT_STEPS as step, idx (step.id)}
                  {@const isDone = idx < activeBootStepIndex}
                  {@const isActive = idx === activeBootStepIndex}
                  <span
                    class="boot-step"
                    class:done={isDone}
                    class:active={isActive}
                  >
                    <span class="boot-step-dot"></span>
                    <span>{step.label}</span>
                  </span>
                  {#if idx < BOOT_STEPS.length - 1}
                    <span class="boot-step-sep">·</span>
                  {/if}
                {/each}
              </div>
            </div>
          </div>
        </div>
      </div>
    {:else}
      <div class="welcome-stage">
        <div class="welcome-topbar">
          {#if !overview?.status.tor_socks5_active}
            <button type="button" class="ghost welcome-image-btn" onclick={() => (imageWorkspace = true)}>
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <rect x="3" y="3" width="18" height="18" rx="3" />
                <circle cx="8.5" cy="8.5" r="1.5" />
                <path d="m21 15-5-5L5 21" />
              </svg>
              <span>Create Image</span>
            </button>
          {/if}
          {@render appMenuDropdown()}
        </div>
        <div class="consumer-empty">
          <div class="consumer-card welcome-hero-card">
            <div class="welcome-logo-tile" aria-hidden="true">
              <img src={lucidLogo} alt="" width="48" height="48" />
            </div>
            {#if publicPoolConnecting}
              <div class="public-pool-connecting" role="status" aria-live="polite">
                <div class="public-pool-connecting-head">
                  <span class="pool-pulse-dot" class:idle={publicPoolWaitTimedOut} aria-hidden="true"></span>
                  <strong>
                    {publicPoolWaitTimedOut
                      ? "No Public Pool models found yet"
                      : "Connecting to the Public Community Pool…"}
                  </strong>
                </div>
                <p class="public-pool-connecting-sub">
                  {publicPoolWaitTimedOut
                    ? consumerView
                      ? "No volunteer models have responded yet. Check again in a moment, or paste a Trusted Circle invite below."
                      : "No volunteer models have responded yet. Check again in a moment, or download a private starter model below."
                    : "Finding verified volunteer models over an isolated ephemeral identity. Chat opens automatically as soon as models appear."}
                </p>
                <div class="public-pool-connecting-actions">
                  <button
                    type="button"
                    class="ghost"
                    disabled={busy || refreshingPublicPool}
                    onclick={async () => {
                      if (refreshingPublicPool) return;
                      refreshingPublicPool = true;
                      publicPoolWaitTimedOut = false;
                      publicPoolPollNonce += 1;
                      try {
                        await refresh(false);
                      } finally {
                        refreshingPublicPool = false;
                      }
                    }}
                  >
                    {refreshingPublicPool ? "Checking…" : "Refresh Now"}
                  </button>
                  <button
                    type="button"
                    class="ghost"
                    disabled={busy}
                    onclick={() =>
                      handleTogglePolicy(
                        { public_consume_enabled: false },
                        "Public Community Pool turned off"
                      )}
                  >
                    Turn Off Public Pool
                  </button>
                </div>
              </div>
            {/if}
            {#if !consumerView}
              <h1>Welcome to LUCID</h1>
              <p class="subtitle">
                Private, verifiable AI powered by your own devices and Trusted Circle. Enable a
                model on this machine or join a circle invite to start chatting.
              </p>
              {#if heroStarter && !overview?.status.tor_socks5_active}
                <div class="starter-hero" role="group" aria-labelledby="starter-hero-name">
                  <div class="starter-hero-eyebrow">
                    {heroStarter.id === starterStatus?.recommended_id
                      ? "Recommended for this device"
                      : "Starter model"}
                  </div>
                  <div class="starter-hero-title">
                    <span id="starter-hero-name" class="starter-hero-name">{heroStarter.name}</span>
                    <span class="row-fit">{@render starterBadges(heroStarter)}</span>
                  </div>
                  <div class="starter-hero-meta">
                    {heroStarter.description} · {formatBytes(heroStarter.total_bytes)} · SHA-256 verified
                  </div>
                  {@render starterControls(heroStarter, true)}
                  {#if starterError}
                    <div class="starter-error" role="alert">{starterError}</div>
                  {/if}
                </div>
              {/if}
              <div class="consumer-actions">
                <button
                  type="button"
                  class:primary={!heroStarter || Boolean(overview?.status.tor_socks5_active)}
                  onclick={() => handleOpenModels("text")}
                  disabled={!overview}
                >
                  Browse Models
                </button>
                <button type="button" onclick={() => openJoinModal()} disabled={busy || !overview}>
                  Join Invite
                </button>
                {#if overview && !overview.status.public_consume_enabled}
                  <button
                    type="button"
                    class="ghost"
                    disabled={busy}
                    onclick={() =>
                      handleTogglePolicy(
                        { public_consume_enabled: true },
                        "Public Community Pool enabled (pseudonymous, text-only)"
                      )}
                  >
                    Use Public Pool
                  </button>
                {/if}
                <button type="button" class="ghost" onclick={handleOpenTour}>
                  Take a Tour
                </button>
              </div>
            {:else if trustedCircleDevices.length === 0}
              <h1>Welcome to LUCID</h1>
              <p class="subtitle">
                {#if overview?.status.tor_socks5_active}
                  Paste a one-time invite link from your Trusted Circle to start chatting over Tor.
                {:else}
                  Paste a one-time invite link from one of your other devices or friends to start chatting privately.
                {/if}
              </p>
              <textarea
                rows="3"
                placeholder="Paste an invite link or type a spoken code like 742-coral-pine"
                bind:value={joinInput}
                disabled={joinBusy}
                spellcheck="false"
                autocomplete="off"
                aria-label="Invite link or spoken code"
              ></textarea>
              <div class="consumer-actions">
                <button
                  type="button"
                  class="primary"
                  onclick={handleJoinInvite}
                  disabled={joinBusy || !(joinInviteLink || joinSpokenCode)}
                >
                  {joinBusy ? "Joining…" : "Join Circle"}
                </button>
                {#if overview && !overview.status.public_consume_enabled}
                  <button
                    type="button"
                    disabled={busy}
                    onclick={() =>
                      handleTogglePolicy(
                        { public_consume_enabled: true },
                        "Public Community Pool enabled (pseudonymous, text-only)"
                      )}
                  >
                    Use Public Pool
                  </button>
                {/if}
                <button type="button" class="ghost" onclick={handleOpenTour}>
                  Take a Tour
                </button>
              </div>
            {:else}
              <h1>Connected to your Trusted Circle</h1>
              <p class="subtitle">
                Looking for ready models across your circle…
              </p>
              <div class="consumer-actions">
                <button type="button" class="primary" onclick={() => refresh(false)} disabled={busy}>
                  Refresh Models
                </button>
                <button type="button" onclick={() => openJoinModal()} disabled={busy}>
                  Join Another Device
                </button>
                <button type="button" class="ghost" onclick={handleOpenTour}>
                  Take a Tour
                </button>
              </div>
            {/if}
          </div>
        </div>
      </div>
    {/if}
    {#if monitorPanelOpen}
      <aside class="monitor-panel" aria-label="Activity Monitor">
        <MonitorWindow docked onClose={handleCloseMonitorPanel} />
      </aside>
    {/if}
  </main>

  <!-- Persistent bottom status footer (stays pinned bottom-left even when sidebar is closed) -->
  <footer class="app-footer" aria-label="Connection status">
    <div class="footer-left">
      <button
        type="button"
        class="footer-status-btn"
        onclick={handleOpenPeers}
        disabled={!overview}
        title={brandStatusTitle}
        aria-label={brandStatusTitle}
      >
        <span
          class="dot"
          class:green={overview?.status.state === "connected" && !overview?.status.paused_reason}
          class:amber={Boolean(overview?.status.paused_reason)}
        ></span>
        <span>{footerStatusLabel}</span>
      </button>
      {#if overview?.status.tor_socks5_active}
        <button
          type="button"
          class="footer-tor-chip"
          onclick={handleOpenPeers}
          title={`Fail-closed Tor SOCKS5 via ${overview.status.tor_socks5_proxy ?? "127.0.0.1:9050"}`}
        >
          Tor SOCKS5
        </button>
      {/if}
      {#if servingActivity?.badgeText}
        <button
          type="button"
          class="footer-serving-chip"
          class:live-public={servingActivity.liveCaller === "public"}
          class:live-circle={servingActivity.liveCaller === "circle"}
          onclick={handleOpenMonitor}
          title={servingActivity.tooltip ?? "Open Activity Monitor"}
        >
          <span
            class="serving-dot"
            class:pulsing={servingActivity.liveCaller !== null}
            aria-hidden="true"
          ></span>
          <span>{servingActivity.badgeText}</span>
        </button>
      {/if}
    </div>
    <div class="footer-right">
      {#if updateCheck?.update_available}
        <button
          type="button"
          class="footer-link-btn accent"
          onclick={() => handleOpenSettings("general")}
          title={`Update available: ${updateCheck.latest_tag}`}
        >
          Update {updateCheck.latest_tag}
        </button>
      {:else if overview}
        <span class="footer-meta">
          {chatModels.length} {chatModels.length === 1 ? "model" : "models"} ready{#if (overview.pool?.total_pool_bytes ?? 0) > 0}{" · "}{formatPoolMemory(overview.pool?.total_pool_bytes ?? 0)} pool{/if}
        </span>
      {/if}
    </div>
  </footer>
</div>

<!-- Models Catalog Sheet / Modal -->
{#if showModelsModal && !consumerView}
  <div class="backdrop">
    <div class="modal models-modal" role="dialog" aria-modal="true" aria-labelledby="models-modal-title">
      <div class="modal-head models-modal-head">
        <div class="models-modal-head-left">
          <h2 id="models-modal-title">Models</h2>
          {#if !overview?.status.tor_socks5_active}
            <div class="models-mode-tabs" role="tablist" aria-label="Model categories">
              <button
                type="button"
                role="tab"
                class="models-mode-tab"
                class:active={modelsTab === "text"}
                aria-selected={modelsTab === "text"}
                onclick={() => (modelsTab = "text")}
              >
                <span>Text</span>
                {#if overview && overview.models.length > 0}
                  <span class="models-mode-count">{overview.models.length}</span>
                {/if}
              </button>
              <button
                type="button"
                role="tab"
                class="models-mode-tab"
                class:active={modelsTab === "images"}
                aria-selected={modelsTab === "images"}
                onclick={() => {
                  modelsTab = "images";
                  void refreshLumenStatus();
                }}
              >
                <span>Images</span>
                {#if lumenStatus.models.length > 0}
                  <span class="models-mode-count">{lumenStatus.models.length}</span>
                {/if}
              </button>
            </div>
          {/if}
        </div>
        <div class="models-modal-head-actions">
          {#if modelsTab === "text" && !autoDiscoverEnabled}
            <button
              type="button"
              class="ghost small models-discover-btn"
              onclick={() => void handleDiscoverForMe()}
              disabled={discoveringModels || reloadingModels || busy}
              title="Read-only scan for installed inference engines (LM Studio, HuggingFace cache, llama.cpp, Jan, GPT4All, Downloads) and compatible local GGUF models. Nothing is shared without clicking Provide."
            >
              <span>{discoveringModels ? "Discovering…" : "Discover for me"}</span>
            </button>
          {/if}
          <button
            type="button"
            class="ghost small models-reload-btn"
            onclick={() => {
              if (modelsTab === "images") {
                void refreshLumenStatus();
              } else {
                void handleReloadModels(false);
              }
            }}
            disabled={(modelsTab === "images" ? lumenLoading : reloadingModels || discoveringModels) || busy}
            title={modelsTab === "images"
              ? "Refresh local image runtime and installed image models"
              : autoDiscoverEnabled
                ? "Rescan local model folders, installed inference engines, HuggingFace cache, and network catalog"
                : "Rescan local model folders, Ollama, LM Studio, and network catalog"}
            aria-label="Reload models"
          >
            <svg
              class="reload-ico"
              class:spinning={modelsTab === "images" ? lumenLoading : reloadingModels}
              viewBox="0 0 20 20"
              fill="none"
              stroke="currentColor"
              stroke-width="1.75"
              stroke-linecap="round"
              stroke-linejoin="round"
              aria-hidden="true"
            >
              <path d="M16.5 10a6.5 6.5 0 1 1-1.7-4.4" />
              <path d="M16.5 3.8v3.6h-3.6" />
            </svg>
            <span>{(modelsTab === "images" ? lumenLoading : reloadingModels) ? "Reloading…" : "Reload"}</span>
          </button>
          {@render modalCloseBtn(() => (showModelsModal = false))}
        </div>
      </div>
      <div class="models-modal-body">
  {#if modelsTab === "images" && !overview?.status.tor_socks5_active}
    {@const activeDownload = lumenStatus.download}
    {@const isDownloadingAny = activeDownload?.state === "downloading"}
    <div class="images-models-view">
      {#if lumenModalError || lumenError || (activeDownload?.state === "error" && activeDownload.error)}
        <div class="modal-error" role="alert">
          {lumenModalError || lumenError || activeDownload?.error}
        </div>
      {/if}

      {#if !lumenStatus.configured && !isDownloadingAny}
        <div class="card compact images-runtime-banner">
          <div class="toggle-row">
            <div>
              <div class="row-label">Local Image Runtime</div>
              <div class="row-help">
                {#if lumenStatus.managed_runtime_available}
                  Downloading any model below will automatically install and verify the <span class="mono">stable-diffusion.cpp</span> runtime.
                {:else}
                  {lumenStatus.managed_runtime_unavailable_reason ??
                    "No pinned managed runtime is available for this platform."}
                {/if}
              </div>
            </div>
            <div class="actions">
              {#if lumenStatus.managed_runtime_available}
                <button
                  type="button"
                  class="ghost"
                  disabled={lumenModalBusy !== null || lumenLoading}
                  onclick={() => void handleInstallImageRuntime()}
                >
                  {lumenModalBusy === "runtime" ? "Installing…" : "Install Runtime Only"}
                </button>
              {/if}
            </div>
          </div>
        </div>
      {/if}

      <section class="images-section" aria-labelledby="curated-image-models-heading">
        <div class="images-section-head">
          <h3 id="curated-image-models-heading">Image Models</h3>
          <span class="badge" class:on={lumenStatus.models.length > 0}>
            {lumenStatus.models.length === 0
              ? "None installed"
              : `${lumenStatus.models.length} installed`}
          </span>
        </div>

        <div class="card compact images-list-card">
          {#each curatedImageCatalog as item, idx (item.id)}
            {@const isThisDownloading = isDownloadingAny && activeDownload?.id === item.id}
            {@const dlPct =
              isThisDownloading && activeDownload && activeDownload.total_bytes > 0
                ? Math.min(
                    100,
                    Math.round((activeDownload.downloaded_bytes / activeDownload.total_bytes) * 100)
                  )
                : 0}
            {#if idx > 0}
              <div class="divider compact"></div>
            {/if}
            <div class="image-catalog-row">
              <div class="toggle-row">
                <div>
                  <div class="row-label">{item.name}</div>
                  <div class="row-help">
                    {item.description} · {formatBytes(item.total_bytes)} · {item.recommended_vram_gib} GiB VRAM · SHA-256 verified
                  </div>
                </div>
                <div class="actions">
                  {#if item.installed}
                    <span class="badge on">Installed</span>
                    <button
                      type="button"
                      class="ghost danger-link"
                      disabled={lumenModalBusy !== null || lumenLoading || isDownloadingAny}
                      onclick={() => void handleRemoveImageModel(item.id)}
                    >
                      {lumenModalBusy === `remove:${item.id}` ? "Removing…" : "Remove"}
                    </button>
                  {:else if isThisDownloading}
                    <button
                      type="button"
                      class="ghost"
                      disabled={lumenModalBusy === "cancel-download"}
                      onclick={() => void handleCancelImageDownload()}
                    >
                      Cancel
                    </button>
                  {:else}
                    <button
                      type="button"
                      class:primary={lumenStatus.models.length === 0 && idx === 0}
                      disabled={lumenModalBusy !== null || lumenLoading || isDownloadingAny}
                      onclick={() => void handleDownloadImageModel(item.id)}
                    >
                      {lumenModalBusy === `download:${item.id}` ? "Starting…" : "Download"}
                    </button>
                  {/if}
                </div>
              </div>

              {#if isThisDownloading && activeDownload}
                <div class="image-dl-progress">
                  <div class="image-dl-track" role="progressbar" aria-valuenow={dlPct} aria-valuemin={0} aria-valuemax={100}>
                    <div class="image-dl-fill" style={`width: ${dlPct}%`}></div>
                  </div>
                  <div class="image-dl-meta">
                    <span>
                      {#if activeDownload.phase === "runtime"}
                        Installing &amp; verifying image runtime…
                      {:else if activeDownload.phase === "verifying"}
                        Verifying SHA-256 ({activeDownload.file_index}/{activeDownload.file_count})…
                      {:else}
                        Downloading file {activeDownload.file_index}/{activeDownload.file_count} ({activeDownload.current_file})
                      {/if}
                    </span>
                    <span class="mono">
                      {dlPct}% · {formatBytes(activeDownload.downloaded_bytes)} / {formatBytes(activeDownload.total_bytes)}
                    </span>
                  </div>
                </div>
              {/if}
            </div>
          {/each}
        </div>
      </section>

      {#if customInstalledImageModels.length > 0}
        <section class="images-section" aria-labelledby="custom-image-models-heading">
          <div class="images-section-head">
            <h3 id="custom-image-models-heading">Custom Local Models</h3>
            <span class="badge on">{customInstalledImageModels.length} imported</span>
          </div>
          <div class="card compact images-list-card">
            {#each customInstalledImageModels as model, idx (model.alias)}
              {#if idx > 0}
                <div class="divider compact"></div>
              {/if}
              <div class="toggle-row">
                <div>
                  <div class="row-label">{model.alias}</div>
                  <div class="row-help">{formatImageProfileLabel(model.profile)}</div>
                </div>
                <div class="actions">
                  <span class="badge on">Installed</span>
                  <button
                    type="button"
                    class="ghost danger-link"
                    disabled={lumenModalBusy !== null || lumenLoading || isDownloadingAny}
                    onclick={() => void handleRemoveImageModel(model.alias)}
                  >
                    {lumenModalBusy === `remove:${model.alias}` ? "Removing…" : "Remove"}
                  </button>
                </div>
              </div>
            {/each}
          </div>
        </section>
      {/if}

      <div class="images-footer">
        <button
          type="button"
          class="ghost"
          onclick={() => (showLocalImageImport = !showLocalImageImport)}
        >
          {showLocalImageImport ? "Hide local file import" : "Import local files…"}
        </button>
        <button
          type="button"
          class="ghost"
          onclick={() => {
            showModelsModal = false;
            handleOpenSettings("images");
          }}
        >
          Image Engine Settings…
        </button>
      </div>

      {#if showLocalImageImport}
        <div class="card compact images-local-import">
          <div class="toggle-row">
            <div>
              <div class="row-label">Import Existing Local Weights</div>
              <div class="row-help">
                {IMAGE_MODEL_CATALOG.find((c) => c.profile === localImportProfile)?.filesHint ??
                  "Select local SafeTensors or GGUF files."}
              </div>
            </div>
            <div class="actions">
              <select
                class="local-import-select"
                aria-label="Local model architecture"
                bind:value={localImportProfile}
                disabled={lumenModalBusy !== null || lumenLoading || isDownloadingAny}
              >
                <option value="flux3-klein">FLUX.3 Klein</option>
                <option value="qwen-image-2.1-turbo">Qwen Image 2.1 Turbo</option>
                <option value="sd15">Stable Diffusion 1.5</option>
              </select>
              <button
                type="button"
                disabled={lumenModalBusy !== null || lumenLoading || isDownloadingAny}
                onclick={() => void handleImportImageModel(localImportProfile)}
              >
                {lumenModalBusy === `import:${localImportProfile}` ? "Importing…" : "Choose Files…"}
              </button>
            </div>
          </div>
        </div>
      {/if}
    </div>
  {:else}
  {#if gpuPool || trustedCircleDevices.length > 0}
    {@const poolSegs = gpuPool ? buildPoolSegments(gpuPool) : []}
    {@const pathInfo = gpuPool
      ? poolPathIndicator(gpuPool, overview?.status.active_path)
      : {
          label: trustedCircleDevices.some((p) => p.online && p.path === "direct")
            ? "LAN"
            : trustedCircleDevices.some((p) => p.online && p.path === "dcutr")
              ? "Direct"
              : trustedCircleDevices.some((p) => p.online && p.path === "relayed")
                ? "Relayed"
                : "Offline",
          tone: trustedCircleDevices.some((p) => p.online && p.path === "direct")
            ? ("lan" as const)
            : trustedCircleDevices.some((p) => p.online && p.path === "dcutr")
              ? ("direct" as const)
              : trustedCircleDevices.some((p) => p.online && p.path === "relayed")
                ? ("relayed" as const)
                : ("local" as const),
        }}
    {@const poolTotal = gpuPool
      ? (gpuPool.total_pool_bytes > 0 ? gpuPool.total_pool_bytes : gpuPool.local_usable_bytes)
      : 0}
    {@const helperIds = new Set((gpuPool?.online_helpers ?? []).map((h) => h.peer_id).filter(Boolean))}
    {@const nonHelperCircleDevices = trustedCircleDevices.filter((p) => !helperIds.has(p.peer_id))}
    {@const onlineCircleCount = trustedCircleDevices.filter((p) => p.online).length}
    {@const remoteReadyCount = (overview?.models ?? []).filter((m) => !m.on_device && m.can_request).length}
    {@const circleLabels = overview?.status.peer_labels ?? {}}
    {@const clientCircleHeadline = clientOnlyMode || (poolSegs.length === 0 && trustedCircleDevices.length > 0)}
    <section class="pool-strip" aria-label={clientCircleHeadline ? "Trusted Circle" : "Available GPU Pool"}>
      <div class="pool-card">
        <div class="pool-top">
          <div class="pool-summary">
            <span class="pool-icon" aria-hidden="true">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">
                <path d="M8.25 3v1.5M4.5 8.25H3m18 0h-1.5M4.5 12H3m18 0h-1.5m-15 3.75H3m18 0h-1.5M8.25 19.5V21M12 3v1.5m0 15V21m3.75-18v1.5m0 15V21m-9-1.5h10.5a2.25 2.25 0 0 0 2.25-2.25V6.75a2.25 2.25 0 0 0-2.25-2.25H6.75A2.25 2.25 0 0 0 4.5 6.75v10.5a2.25 2.25 0 0 0 2.25 2.25Zm.75-12h9v9h-9v-9Z" />
              </svg>
            </span>
            <div class="pool-title-group">
              <div class="pool-headline">
                {#if clientCircleHeadline}
                  <span class="pool-label">Trusted Circle:</span>
                  {#if trustedCircleDevices.length === 0}
                    <strong class="pool-total">Client Mode</strong>
                    <span class="pool-breakdown">· Join an invite link to chat with your circle’s models</span>
                  {:else}
                    <strong class="pool-total">
                      {onlineCircleCount > 0
                        ? `${onlineCircleCount} ${onlineCircleCount === 1 ? "device" : "devices"} online`
                        : `${trustedCircleDevices.length} ${trustedCircleDevices.length === 1 ? "device" : "devices"} enrolled`}
                    </strong>
                    <span class="pool-breakdown">
                      · {remoteReadyCount} {remoteReadyCount === 1 ? "remote model" : "remote models"} ready
                    </span>
                  {/if}
                {:else}
                  <span class="pool-label">Available GPU Pool:</span>
                  <strong class="pool-total">{formatPoolMemory(poolTotal)}</strong>
                  <span class="pool-breakdown">· {poolBreakdownText(poolSegs)}</span>
                {/if}
              </div>
            </div>
          </div>

          <div class="pool-actions">
            <span
              class="pool-path-pill"
              class:lan={pathInfo.tone === "lan"}
              class:direct={pathInfo.tone === "direct"}
              class:relayed={pathInfo.tone === "relayed"}
              class:paused={pathInfo.tone === "paused"}
              title={pathInfo.tone === "paused"
                ? "GPU slicing paused on relayed or cellular link — local models remain available"
                : `Active path: ${pathInfo.label}`}
            >
              <span class="pool-path-dot"></span>
              {pathInfo.label}
            </span>
            {#if !clientOnlyMode}
              <button
                class="pool-action-btn"
                onclick={() => {
                  showModelsModal = false;
                  handleOpenSettings("resources");
                }}
                disabled={!overview}
                title="Adjust memory and disk allocation for this device"
              >
                <svg class="pool-btn-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M10.5 6h9.75M10.5 6a1.5 1.5 0 1 1-3 0m3 0a1.5 1.5 0 1 0-3 0M3.75 6H7.5m3 12h9.75m-9.75 0a1.5 1.5 0 0 1-3 0m3 0a1.5 1.5 0 0 0-3 0m-3.75 0H7.5m9-6h3.75m-3.75 0a1.5 1.5 0 0 1-3 0m3 0a1.5 1.5 0 0 0-3 0m-9.75 0h9.75" />
                </svg>
                <span>Allocation</span>
              </button>
              <button
                class="pool-action-btn"
                onclick={handleOpenCluster}
                disabled={!overview}
                title="Configure Trusted-Circle GPU cluster, slice distribution, and relay guard"
              >
                <svg class="pool-btn-icon" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="M6.429 9.75 2.25 12l4.179 2.25m0-4.5 5.571 3 5.571-3m-11.142 0L2.25 7.5 12 2.25l9.75 5.25-4.179 2.25m0 0L21.75 12l-4.179 2.25m0 0 4.179 2.25L12 21.75 2.25 16.5l4.179-2.25m11.142 0-5.571 3-5.571-3" />
                </svg>
                <span>Cluster</span>
              </button>
            {/if}
          </div>
        </div>

        {#if overview?.probe}
          {@const rtUpdate = runtimeUpdateButton(
            overview.probe.runtime,
            Boolean(overview.status.tor_socks5_active),
            busy || runtimeBusy,
          )}
          {#if rtUpdate}
            <div class="card compact runtime-update-banner">
              <div class="toggle-row">
                <div>
                  <div class="row-label">Inference Runtime Update Available</div>
                  <div class="row-help">
                    Optional upgrade to <span class="mono">llama.cpp {overview.probe.runtime.latest_tag}</span> for newer model architectures (such as Mistral 5 Nano). Existing <span class="mono">{overview.probe.runtime.installed_tag}</span> clusters keep working until updated; update helpers together to stay in the same sharding group.
                  </div>
                </div>
                <div class="actions">
                  <button
                    type="button"
                    class="primary"
                    disabled={rtUpdate.disabled}
                    title={overview.status.tor_socks5_active
                      ? "Runtime downloads are disabled in Tor mode"
                      : undefined}
                    onclick={updateRuntime}
                  >
                    {runtimeBusy ? "Installing & verifying…" : rtUpdate.label}
                  </button>
                </div>
              </div>
            </div>
          {/if}
        {/if}

        {#if !clientOnlyMode && poolSegs.length > 0}
          <div class="pool-bar" role="img" aria-label={`GPU pool allocation: ${poolBreakdownText(poolSegs)}`}>
            {#each poolSegs as seg (seg.key)}
              <div
                class="pool-seg {seg.variant}"
                class:paused={seg.paused}
                style={`flex-grow: ${Math.max(seg.bytes, 1)};`}
                title={`${seg.label}: ${formatPoolMemory(seg.bytes)}${seg.backend ? ` · ${seg.backend}` : ""}${seg.paused ? " · Paused on Relay" : ""}`}
              >
                <span class="pool-seg-text">
                  {seg.label} · {formatPoolMemory(seg.bytes)}
                </span>
              </div>
            {/each}
          </div>
        {/if}

        {#if nonHelperCircleDevices.length > 0}
          <div class="circle-strip-row" aria-label="Trusted Circle devices">
            <span class="circle-strip-label">Trusted Circle</span>
            <div class="circle-chips">
              {#if clientCircleHeadline}
                <span class="circle-chip local">
                  <span class="circle-chip-dot online"></span>
                  <span>{overview?.status.device_name || overview?.probe?.hardware.device_name || "This Device"}</span>
                  <span class="circle-chip-meta">Client</span>
                </span>
              {/if}
              {#each nonHelperCircleDevices as peer, idx (peer.peer_id)}
                <button
                  type="button"
                  class="circle-chip"
                  class:offline={!peer.online}
                  onclick={handleOpenPeers}
                  title={`${circleLabels[peer.peer_id] || shortPeerId(peer.peer_id)} · ${shortCirclePathLabel(peer.path, peer.online)} (click to manage or name)`}
                >
                  <span class="circle-chip-dot" class:online={peer.online}></span>
                  <span>
                    {circleLabels[peer.peer_id] ||
                      (nonHelperCircleDevices.length === 1 ? "Circle Device" : `Circle Device ${idx + 1}`)}
                  </span>
                  <span class="circle-chip-meta">{shortCirclePathLabel(peer.path, peer.online)}</span>
                </button>
              {/each}
            </div>
            <button type="button" class="circle-manage-link" onclick={handleOpenPeers}>
              Name / Manage
            </button>
          </div>
        {/if}
      </div>
    </section>
  {/if}

  {#if starterStatus && !overview?.status.tor_socks5_active}
    <section class="starter-strip" aria-label="Starter models">
      <button
        type="button"
        class="ghost starter-strip-head"
        aria-expanded={starterSectionOpen}
        aria-controls="starter-strip-grid"
        onclick={() => (starterExpanded = !starterSectionOpen)}
      >
        <span class="starter-strip-title">Starter Models</span>
        <span class="starter-strip-sub">One-click text + vision models · SHA-256 verified from Hugging Face</span>
        <span class="badge" class:on={starterInstalledCount > 0}>
          {starterDownloadActive
            ? "Downloading…"
            : starterInstalledCount === 0
              ? "None installed"
              : `${starterInstalledCount} installed`}
        </span>
        <svg
          class="starter-chevron"
          class:open={starterSectionOpen}
          viewBox="0 0 20 20"
          fill="none"
          stroke="currentColor"
          stroke-width="1.8"
          stroke-linecap="round"
          stroke-linejoin="round"
          aria-hidden="true"
        >
          <path d="m6 8 4 4 4-4" />
        </svg>
      </button>
      {#if starterSectionOpen}
        {#if starterError}
          <div class="starter-error" role="alert">{starterError}</div>
        {/if}
        <div class="starter-grid" id="starter-strip-grid">
          {#each starterStatus.models as item (item.id)}
            <div class="starter-tile" class:recommended={item.id === starterStatus.recommended_id}>
              <div class="starter-tile-head">
                <span class="starter-tile-name" title={item.description}>{item.name}</span>
                {#if item.id === starterStatus.recommended_id}
                  <span class="starter-reco">Recommended</span>
                {/if}
              </div>
              <div class="row-fit">{@render starterBadges(item)}</div>
              <div class="starter-tile-meta">
                {formatBytes(item.total_bytes)} · {item.recommended_ram_gib} GB+ memory
              </div>
              {@render starterControls(item, false)}
            </div>
          {/each}
        </div>
      {/if}
    </section>
  {/if}

  <div class="workspace">
    <aside class="sidebar">
      <div class="sidebar-controls">
        <input type="search" placeholder="Find a model…" bind:value={search} />
        <div class="segmented" role="tablist" aria-label="Filter models">
          <button
            class:active={filter === "all"}
            onclick={() => (filter = "all")}
            role="tab"
            aria-selected={filter === "all"}
          >
            All
          </button>
          <button
            class:active={filter === "local"}
            onclick={() => (filter = "local")}
            role="tab"
            aria-selected={filter === "local"}
          >
            Local
          </button>
          <button
            class:active={filter === "sharing"}
            onclick={() => (filter = "sharing")}
            role="tab"
            aria-selected={filter === "sharing"}
          >
            Sharing
          </button>
          <button
            class:active={filter === "fits_pool"}
            onclick={() => (filter = "fits_pool")}
            role="tab"
            aria-selected={filter === "fits_pool"}
          >
            Fits in pool
          </button>
        </div>
        {#if detectedEnginesSummary}
          <div
            class="detected-engines-strip"
            title={autoDiscoverEnabled
              ? "Read-only auto-discovery active. Discovered models are never shared until you click Provide."
              : "Detected local inference tools (click Discover for me to scan HuggingFace cache, llama.cpp, Jan, GPT4All, and Downloads)."}
          >
            <span class="detected-engines-label">Engines:</span>
            <span class="detected-engines-list">{detectedEnginesSummary}</span>
          </div>
        {/if}
      </div>

      <div class="model-list">
        {#if filteredModels.length === 0}
          <div class="empty-list">
            <p class="empty-title">No models match</p>
            <p class="empty-sub">
              {#if filter === "fits_pool"}
                No models currently fit in your available GPU pool. Connect a trusted helper or adjust allocation.
              {:else}
                Add a local model folder, click Discover for me to scan installed engines, or join a network invite.
              {/if}
            </p>
            {#if filter !== "fits_pool" && !autoDiscoverEnabled}
              <button
                type="button"
                class="ghost small empty-discover-btn"
                onclick={() => void handleDiscoverForMe()}
                disabled={discoveringModels || reloadingModels || busy}
              >
                {discoveringModels ? "Discovering…" : "Discover for me"}
              </button>
            {/if}
          </div>
        {:else}
          {#each filteredModels as model (model.id)}
            {@const fitBadge = modelPoolBadge(model)}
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
                  <span class="chip">Restart</span>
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
              {#if fitBadge || model.supports_vision}
                <div class="row-fit">
                  {#if fitBadge}
                    <span
                      class="fit-chip"
                      class:local={fitBadge.tone === "local"}
                      class:sharded={fitBadge.tone === "sharded"}
                      class:needs-memory={fitBadge.tone === "needs_memory"}
                    >
                      {fitBadge.label}
                    </span>
                  {/if}
                  {#if model.supports_vision}
                    <span class="fit-chip vision" title="Supports image inputs (PNG, JPEG, WebP, GIF)">
                      Vision
                    </span>
                  {/if}
                </div>
              {/if}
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
        {@const selectedFitBadge = modelPoolBadge(selectedModel)}
        {@const keepWarm = keepWarmControl(selectedModel, overview?.status)}
        {@const selectedCanRun =
          selectedModel.pool_mode !== "needs_memory" &&
          (selectedModel.can_request ||
            selectedModel.available_locally ||
            (selectedModel.on_device && modelFitsInPool(selectedModel) && !selectedModel.needs_restart))}
        <div class="detail-inner">
          <div class="detail-header">
            <div>
              <div class="detail-title-row">
                <h1>{selectedModel.name}</h1>
                {#if selectedFitBadge}
                  <span
                    class="badge fit-badge"
                    class:on={selectedFitBadge.tone === "local"}
                    class:sharded={selectedFitBadge.tone === "sharded"}
                    class:warn={selectedFitBadge.tone === "needs_memory"}
                  >
                    {selectedFitBadge.label}
                  </span>
                {/if}
                {#if selectedModel.supports_vision}
                  <span class="badge vision" title="Accepts PNG, JPEG, WebP, and GIF images">
                    Vision
                  </span>
                {/if}
              </div>
              <p class="subtitle">
                {sourceLabel(selectedModel.source)}
                {#if selectedModel.size_bytes > 0}
                  · {formatBytes(selectedModel.size_bytes)}
                {/if}
                {#if selectedModel.quantization}
                  · {selectedModel.quantization}
                {/if}
                {#if selectedModel.supports_vision}
                  · Text + Images (PNG, JPEG, WebP, GIF)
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
              <span
                class="badge"
                class:on={selectedCanRun && selectedFitBadge?.tone !== "sharded"}
                class:sharded={selectedCanRun && selectedFitBadge?.tone === "sharded"}
                class:warn={!selectedCanRun && selectedFitBadge?.tone === "needs_memory"}
              >
                {#if selectedModel.needs_restart}
                  Restart to load
                {:else if selectedCanRun}
                  {selectedFitBadge ? selectedFitBadge.label : "Ready"}
                {:else if selectedFitBadge?.tone === "needs_memory"}
                  {selectedFitBadge.label}
                {:else}
                  Join or enable
                {/if}
              </span>
            </div>

            {#if !clientOnlyMode || selectedModel.on_device}
              <div class="divider"></div>

              <div class="toggle-row">
                <div>
                  <div class="row-label">Help provide to my network</div>
                  <div class="row-help">
                    {#if selectedModel.needs_restart}
                      Approved to provide — restart the LUCID service to start the local inference worker
                    {:else if selectedModel.providing}
                      Sharing with your authorized network · auto-pauses on battery &amp; high heat
                    {:else if !selectedModel.on_device}
                      Only models stored on this device can be provided right now
                    {:else if selectedModel.pool_mode === "sharded" || (selectedModel.fits_pool === true && selectedModel.fits_local === false)}
                      Fits in your cluster GPU pool — runs sharded across trusted devices
                    {:else if selectedModel.pool_mode === "needs_memory" && (selectedModel.shortfall_bytes ?? 0) > 0}
                      Needs +{formatPoolMemory(selectedModel.shortfall_bytes ?? 0)} more GPU pool memory to run smoothly
                    {:else if !selectedModel.fits_hardware && !modelFitsInPool(selectedModel)}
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
              {#if keepWarm.visible}
                <div class="divider"></div>
                <div class="toggle-row">
                  <div>
                    <div class="row-label">
                      Keep Warm
                      {#if keepWarm.pinned}<span class="badge on keep-warm-badge">Pinned</span>{/if}
                    </div>
                    <div class="row-help">{keepWarm.help}</div>
                  </div>
                  <button
                    type="button"
                    role="switch"
                    aria-checked={keepWarm.pinned}
                    aria-label={`Keep ${selectedModel.name} warm`}
                    title="Keeps this model loaded across idle timeouts and re-warms it after restarts, so it stays available while cluster sharing (and Public Pool cluster sharing, if on) is enabled."
                    class="hig-switch"
                    class:on={keepWarm.pinned}
                    disabled={busy || savingKeepWarm !== null || (keepWarm.atLimit && !keepWarm.pinned)}
                    onclick={() => selectedModel && void handleToggleKeepWarm(selectedModel, !keepWarm.pinned)}
                  >
                    <span class="hig-switch-knob"></span>
                  </button>
                </div>
              {/if}
              {#if selectedModel.on_device && selectedModel.source === "local" && selectedModel.cid && !starterStatus?.models.some((s) => s.id.toLowerCase() === selectedModel?.name.toLowerCase())}
                <div class="permission-row">
                  <div>
                    <div class="permission-title">LUCID Verified Cache</div>
                    <div class="muted small">
                      Frees LUCID's verified copy under Application Support — never touches your original LM Studio or Ollama file.
                    </div>
                  </div>
                  <button
                    disabled={busy}
                    onclick={() => selectedModel && void handlePurgeModelCache(selectedModel)}
                  >
                    Remove from Cache
                  </button>
                </div>
              {/if}
            {/if}
          </section>

          <div class="cta-row">
            {#if selectedCanRun}
              <button
                class="primary"
                onclick={() => {
                  chatInitialModel = selectedModel?.name ?? null;
                  showModelsModal = false;
                }}
              >
                Open in Chat
              </button>
              <button onclick={() => selectedModel && handleOpenChat(selectedModel)}>
                Open WebUI ↗
              </button>
            {:else if selectedModel.needs_restart}
              <button class="primary" disabled={busy} onclick={handleRestartService}>
                Restart Service to Load
              </button>
            {:else if !selectedModel.on_device}
              <button class="primary" onclick={() => openJoinModal()}>
                Join Network to Use
              </button>
            {/if}
            {#if !clientOnlyMode && !selectedModel.on_device && selectedModel.peer_count > 0}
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
                  {@const runtime = overview.probe.runtime}
                  {@const update = runtimeUpdateButton(runtime, Boolean(overview.status.tor_socks5_active), busy || runtimeBusy)}
                  <div>
                    <strong>Inference engine:</strong> {runtime.status}
                    {#if runtime.installed_tag} · llama.cpp {runtime.installed_tag}{/if}
                    {#if update}
                      <button
                        disabled={update.disabled}
                        title={overview.status.tor_socks5_active ? "Runtime downloads are disabled in Tor mode" : undefined}
                        onclick={updateRuntime}
                      >
                        {runtimeBusy ? "Installing & verifying…" : update.label}
                      </button>
                    {/if}
                  </div>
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
            <button class="primary" onclick={() => openJoinModal()}>Join with Invite</button>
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
  {/if}
      </div>
    </div>
  </div>
{/if}

<!-- Consumer-First 2-Question Onboarding / Memory & Disk Comfort Sheet -->
{#if (showOnboarding || showAdjustOnboarding) && overview?.probe}
  <OnboardingSheet
    hardware={overview.probe.hardware}
    status={overview.status}
    {busy}
    error={errorBanner}
    adjustMode={showAdjustOnboarding && overview.status.onboarding_completed}
    canInstallImageRuntime={Boolean(
      !overview.status.tor_socks5_active &&
        lumenStatus.managed_runtime_available &&
        !lumenStatus.configured
    )}
    storageDir={overview.status.model_storage_dir ?? null}
    storageIsCustom={Boolean(overview.status.model_storage_is_custom)}
    storageBusy={changingModelStorage}
    onChooseStorageDir={handleChooseModelStorageDir}
    onResetStorageDir={handleResetModelStorageDir}
    onComplete={handleCompleteOnboarding}
    onCancel={() => (showAdjustOnboarding = false)}
  />
{/if}

{#snippet modalCloseBtn(onClose: () => void, disabled = false)}
  <button
    type="button"
    class="ghost modal-close-btn"
    onclick={onClose}
    {disabled}
    aria-label="Close"
    title="Close (Esc)"
  >
    <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
      <path d="M5 5l10 10M15 5 5 15" />
    </svg>
  </button>
{/snippet}

{#snippet starterBadges(item: StarterModelItem)}
  {#if item.fits_local}
    <span class="fit-chip local">Fits on this device</span>
  {:else if item.fits_cluster}
    <span class="fit-chip sharded" title="Runs across your Trusted Circle GPU pool">Cluster</span>
  {:else}
    <span class="fit-chip needs-memory">{item.recommended_ram_gib} GB+ memory</span>
  {/if}
  {#if item.supports_vision}
    <span class="fit-chip vision" title="Understands images you attach in Chat">Vision</span>
  {/if}
{/snippet}

{#snippet starterControls(item: StarterModelItem, prominent: boolean)}
  {@const dl = starterDownload}
  {@const isThis = starterDownloadActive && dl?.id === item.id}
  {@const failed = dl?.state === "error" && dl.id === item.id}
  {@const pct = starterProgressPct(item)}
  {@const locked = starterBusy !== null || starterDownloadActive}
  <div class="starter-controls">
    {#if isThis && dl}
      <div class="image-dl-progress">
        <div
          class="image-dl-track"
          role="progressbar"
          aria-label={`Downloading ${item.name}`}
          aria-valuenow={pct}
          aria-valuemin={0}
          aria-valuemax={100}
        >
          <div class="image-dl-fill" style={`width: ${pct}%`}></div>
        </div>
        <div class="image-dl-meta">
          <span>
            {#if dl.phase === "cancelling"}
              Cancelling…
            {:else if dl.phase === "verifying"}
              Verifying SHA-256 ({dl.file_index}/{dl.file_count})…
            {:else if dl.phase === "registering"}
              Adding to your models…
            {:else}
              Downloading file {dl.file_index}/{dl.file_count}
            {/if}
          </span>
          <span class="mono">
            {pct}% · {dl.downloaded_bytes > 0 ? formatBytes(dl.downloaded_bytes) : "0 B"} / {formatBytes(dl.total_bytes)}
          </span>
        </div>
      </div>
      <div class="starter-actions">
        <button
          type="button"
          class="ghost small"
          disabled={starterBusy === "cancel" || dl.phase === "cancelling" || dl.phase === "registering"}
          onclick={() => void handleStarterCancel()}
        >
          Cancel
        </button>
      </div>
    {:else}
      {#if failed && dl?.error}
        <div class="starter-error" role="alert">{dl.error}</div>
      {/if}
      <div class="starter-actions">
        {#if item.setup === "ready"}
          <span class="badge on">Installed</span>
        {:else if item.setup === "loading"}
          <span
            class="badge"
            title="LUCID’s engine is verifying the weights before listing the model in Chat"
          >
            Loading…
          </span>
        {:else if item.setup === "restart"}
          <button
            type="button"
            class:primary={prominent}
            disabled={locked}
            title="Loads it on this device. LUCID asks before restarting its engine."
            onclick={() => {
              starterError = null;
              pendingStarterSetup = item;
            }}
          >
            {starterBusy === `finish:${item.id}` ? "Restarting…" : "Finish Setup"}
          </button>
        {:else if item.setup === "needs_register"}
          <button
            type="button"
            class:primary={prominent}
            disabled={locked}
            title="Re-verifies the files already on this device and adds the model to Chat. Nothing is downloaded."
            onclick={() => void handleStarterDownload(item, true)}
          >
            {starterBusy === `download:${item.id}` ? "Verifying…" : "Finish Setup"}
          </button>
        {:else}
          <button
            type="button"
            class:primary={prominent}
            disabled={locked || !item.fits_disk}
            title={item.fits_disk
              ? `Downloads ${formatBytes(item.total_bytes)} from Hugging Face; every file is SHA-256 verified`
              : "Not enough free disk space"}
            onclick={() => void handleStarterDownload(item)}
          >
            {#if starterBusy === `download:${item.id}`}
              Starting…
            {:else if failed}
              Retry Download
            {:else if prominent}
              Download &amp; Chat
            {:else}
              Download
            {/if}
          </button>
        {/if}
        {#if item.installed || item.registered}
          <button
            type="button"
            class="ghost small danger-link"
            disabled={locked}
            title="Removes it from LUCID and deletes its starter folder. A verified copy of the weights stays in LUCID’s local content store."
            onclick={() => void handleStarterRemove(item)}
          >
            {starterBusy === `remove:${item.id}` ? "Removing…" : "Remove"}
          </button>
        {/if}
      </div>
    {/if}
  </div>
{/snippet}

<!-- Permission Confirmation Before Providing a Model -->
{#if pendingProvideModel}
  <div class="backdrop">
    <div class="modal" role="dialog" aria-modal="true" aria-labelledby="provide-confirm-title">
      <div class="modal-head">
        <h2 id="provide-confirm-title">Permission to provide {pendingProvideModel.name}?</h2>
        {@render modalCloseBtn(() => (pendingProvideModel = null), busy)}
      </div>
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

<!-- Consent Before Restarting the Engine to Load a Starter Model -->
{#if pendingStarterSetup}
  {@const needsRuntime = Boolean(overview?.probe && overview.probe.runtime.status !== "ready")}
  <div class="backdrop">
    <div class="modal" role="dialog" aria-modal="true" aria-labelledby="starter-setup-title">
      <div class="modal-head">
        <h2 id="starter-setup-title">Load {pendingStarterSetup.name} on this device?</h2>
        {@render modalCloseBtn(() => (pendingStarterSetup = null), starterBusy !== null)}
      </div>
      <p class="subtitle">
        LUCID restarts its engine to load this verified model, so replies in progress will
        stop. The model stays private to this device unless you choose to provide it.
      </p>
      {#if needsRuntime && overview?.probe}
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
      {#if starterError}
        <div class="starter-error" role="alert">{starterError}</div>
      {/if}
      <div class="modal-actions">
        <button onclick={() => (pendingStarterSetup = null)} disabled={starterBusy !== null}>
          Cancel
        </button>
        <button
          class="primary"
          onclick={() => pendingStarterSetup && finishStarterSetup(pendingStarterSetup)}
          disabled={starterBusy !== null}
        >
          {#if runtimeBusy}
            Installing &amp; verifying engine…
          {:else if starterBusy !== null}
            Restarting engine…
          {:else if needsRuntime}
            Install Engine &amp; Restart
          {:else}
            Restart &amp; Load
          {/if}
        </button>
      </div>
    </div>
  </div>
{/if}

<!-- Join Invite Modal (stacks above other sheets) -->
{#if showJoinModal}
  {@const inspection = joinInspectionFor === joinInviteLink ? joinInspection : null}
  {@const previewError = joinInspectionFor === joinInviteLink ? joinInspectError : null}
  {@const joinExpiry = inviteExpiryLabel(inspection?.expires_at, nowMs)}
  {@const inputLocked = joinBusy || joinPhase === "connected"}
  {@const canJoin =
    !inputLocked &&
    (Boolean(joinSpokenCode) || (Boolean(joinInviteLink) && inspection?.valid !== false))}
  <div class="backdrop invite-layer">
    <div class="modal" role="dialog" aria-modal="true" aria-labelledby="join-modal-title">
      <div class="modal-head">
        <h2 id="join-modal-title">Join a Circle</h2>
        {@render modalCloseBtn(closeJoinModal)}
      </div>
      <div class="modal-body join-body">
        {#if nearby?.available && visibleNearby.length > 0 && !inputLocked}
          <section class="nearby-section" aria-labelledby="join-nearby-title">
            <div class="nearby-head" id="join-nearby-title">
              {@render wifiIcon()}
              Nearby on Wi-Fi
              {#if nearby.local_label}
                <span class="nearby-self mono">This device: {nearby.local_label}</span>
              {/if}
            </div>
            {@render nearbyPeerList(
              true,
              clientOnlyMode
                ? "This device can't share back, so it can't start a Mutual Circle. On the other device, open Share Invite → Nearby and choose One-Way Guest."
                : null,
            )}
            <p class="row-help nearby-note">
              {#if clientOnlyMode}
                This device joins as a One-Way Guest: on the other device, open Share Invite → Nearby
                and choose One-Way Guest.
              {:else}
                Pair makes a Mutual Circle: both devices share models &amp; GPU. You'll both confirm a
                6-digit code first.
              {/if}
            </p>
            {#if nearbyError}
              <div class="modal-error" role="alert">{nearbyError}</div>
            {/if}
          </section>
        {/if}
        <p class="subtitle">
          Paste the invite link you were sent — <span class="mono">https://phasebased.net/join#…</span>
          or <span class="mono">lucid://join/…</span> — or type the spoken code you were read. Your
          private key never leaves this device.
        </p>
        <textarea
          class="invite-input mono"
          rows="2"
          placeholder="Paste an invite link or type a spoken code like 742-coral-pine"
          bind:value={joinInput}
          disabled={inputLocked}
          spellcheck="false"
          autocomplete="off"
          aria-label="Invite link or spoken code"
          oninput={() => {
            joinError = null;
            if (joinPhase === "failed") joinPhase = "idle";
          }}
          onkeydown={(e) => {
            if (e.key === "Enter" && !e.shiftKey) {
              e.preventDefault();
              if (canJoin) void handleJoinInvite();
            }
          }}
        ></textarea>

        {#if joinPhase !== "connected"}
          {#if joinInviteLink}
            <div
              class="invite-check"
              class:ok={inspection?.valid === true}
              class:bad={inspection?.valid === false}
              role="status"
              aria-live="polite"
            >
              {#if inspection?.valid}
                <svg class="invite-check-icon" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                  <path d="m5 10.5 3.2 3.2L15 7" />
                </svg>
                <span>
                  Valid invite{#if joinExpiry}{" · "}{joinExpiry}{/if}{#if inspection.issuer_peer_id}{" · "}From
                    <span class="mono">{shortPeerId(inspection.issuer_peer_id)}</span>{:else if inspection.issuer_fingerprint}{" · "}ID
                    <span class="mono">{inspection.issuer_fingerprint}</span>{/if}{" · "}<strong>{inspection.mutual ? "Requests Mutual Circle (share both ways)" : "One-Way Guest invite"}</strong>
                </span>
              {:else if inspection}
                <svg class="invite-check-icon" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" aria-hidden="true">
                  <path d="M6 6l8 8M14 6l-8 8" />
                </svg>
                <span>{inspection.error?.trim() || "This invite isn't valid. Ask for a new one."}</span>
              {:else if previewError}
                <span>Couldn't preview this invite ({previewError}). Joining still verifies it.</span>
              {:else}
                <span class="invite-spinner" aria-hidden="true"></span>
                <span>Checking invite…</span>
              {/if}
            </div>
          {:else if joinSpokenCode}
            <div class="invite-check ok" role="status" aria-live="polite">
              <svg class="invite-check-icon" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <rect x="4" y="9" width="12" height="8" rx="1.8" />
                <path d="M7 9V6.5a3 3 0 0 1 6 0V9" />
              </svg>
              <span>
                <strong>Spoken pairing code detected</strong> · Encrypted CPace handshake ·
                <span class="mono">{joinSpokenCode}</span>
              </span>
            </div>
          {:else if joinInput.trim()}
            <div class="invite-check" role="status" aria-live="polite">
              <span>
                {#if /^\s*\d/.test(joinInput)}
                  Keep typing: a spoken code is 3 digits and 2 words, like
                  <span class="mono">742-coral-pine</span>.
                {:else}
                  Not an invite link or spoken code yet. Paste the whole link, or type a code like
                  <span class="mono">742-coral-pine</span>.
                {/if}
              </span>
            </div>
          {/if}
        {/if}

        {#if inspection?.valid && inspection.mutual && joinPhase !== "connected"}
          {#if clientOnlyMode}
            <p class="row-help join-consent-note">
              This device is in client mode, so it joins as a One-Way Guest: it uses the Circle's
              models but can't share back.
            </p>
          {:else}
            <label class="join-consent">
              <input type="checkbox" bind:checked={joinShareBack} disabled={inputLocked} />
              <span>
                <span class="join-consent-title">Also share my models &amp; GPU back with this Circle</span>
                <span class="row-help">
                  Leave unchecked to join as a One-Way Guest: you use their models, and they don't run jobs
                  on this device.
                </span>
              </span>
            </label>
          {/if}
        {:else if joinSpokenCode && joinPhase !== "connected"}
          {#if clientOnlyMode}
            <p class="row-help join-consent-note">
              This device is in client mode, so it joins as a One-Way Guest: it uses the Circle's
              models but can't share back.
            </p>
          {:else}
            <label class="join-consent">
              <input type="checkbox" bind:checked={joinCodeShareBack} disabled={inputLocked} />
              <span>
                <span class="join-consent-title">Also share my models &amp; GPU back with this Circle</span>
                <span class="row-help">
                  Applies if they invited you to a Mutual Circle. Untick to join as a One-Way Guest: you
                  use their models, and they don't run jobs on this device.
                </span>
              </span>
            </label>
          {/if}
        {/if}

        {#if joinPhase !== "idle"}
          <ol class="join-stepper" aria-label="Join progress">
            {#each joinRunKind === "spoken_code" ? CODE_JOIN_STEPS : LINK_JOIN_STEPS as label, step (step)}
              {@const stepState = joinStepState(step)}
              <li class="join-step {stepState}" aria-current={stepState === "active" ? "step" : undefined}>
                <span class="join-step-mark" aria-hidden="true">
                  {#if stepState === "done"}
                    <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2.4" stroke-linecap="round" stroke-linejoin="round">
                      <path d="m5 10.5 3.2 3.2L15 7" />
                    </svg>
                  {:else if stepState === "failed"}
                    !
                  {:else if stepState === "active"}
                    <span class="invite-spinner"></span>
                  {:else}
                    {step + 1}
                  {/if}
                </span>
                <span class="join-step-label">{label}</span>
              </li>
            {/each}
          </ol>
          {#if joinPhase === "connected"}
            <div class="invite-live connected" role="status">
              <span>
                <strong>{joinAcceptedMutual ? "Mutual Circle active" : "You're in the Circle"}</strong>
                <span class="invite-live-sub">
                  {joinAcceptedMutual
                    ? "You both share models and can pool GPUs. Opening Chat…"
                    : "You can chat with this Circle's models. Opening Chat…"}
                </span>
              </span>
            </div>
          {/if}
        {/if}
        {#if joinError}
          <div class="modal-error" role="alert">{joinError}</div>
        {/if}
      </div>
      <div class="modal-actions">
        {#if joinPhase === "connected"}
          <button class="primary" onclick={() => completeJoin(joinRun)}>Open Chat</button>
        {:else if joinBusy}
          <button onclick={closeJoinModal} title="Joining continues in the background">Hide</button>
          <button class="primary" disabled>Joining…</button>
        {:else}
          <button onclick={closeJoinModal}>Cancel</button>
          <button class="primary" onclick={handleJoinInvite} disabled={!canJoin}>
            {joinPhase === "failed" && joinFailedStep === 1 ? "Retry" : "Join Circle"}
          </button>
        {/if}
      </div>
    </div>
  </div>
{/if}

<!-- Share Invite Modal (stacks above other sheets) -->
{#if showInviteModal && activeInvite}
  {@const shareLink = inviteShareLink(activeInvite)}
  {@const hasUniversalLink = shareLink !== activeInvite.invitation}
  {@const inviteExpiry = inviteExpiryLabel(activeInvite.expires_at, nowMs)}
  {@const inviteExpired = inviteExpiry === "Expired"}
  {@const codeCompleted = pairCode?.state === "completed"}
  {@const codeExpiredHere =
    pairCode !== null && !isPairSessionTerminal(pairCode.state) && nowMs / 1000 >= pairCode.expires_at}
  {@const codeEnded =
    pairCode !== null && !codeCompleted && (pairCodeGone || codeExpiredHere || isPairSessionTerminal(pairCode.state))}
  <div class="backdrop invite-layer">
    <div class="modal" role="dialog" aria-modal="true" aria-labelledby="invite-modal-title">
      <div class="modal-head">
        <h2 id="invite-modal-title">Share Invite</h2>
        {@render modalCloseBtn(closeInviteModal)}
      </div>

      <div class="segmented share-modes" role="tablist" aria-label="How to share">
        <button
          type="button"
          role="tab"
          class:active={shareMode === "code"}
          aria-selected={shareMode === "code"}
          onclick={() => selectShareMode("code")}
        >
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <path d="M20 11.5a8 8 0 0 1-11.6 7.1L4 20l1.4-4.2A8 8 0 1 1 20 11.5z" />
            <path d="M8.5 11.5h.01M12 11.5h.01M15.5 11.5h.01" />
          </svg>
          Spoken Code
        </button>
        <button
          type="button"
          role="tab"
          class:active={shareMode === "link"}
          aria-selected={shareMode === "link"}
          onclick={() => selectShareMode("link")}
        >
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <path d="M10 13.5a4.5 4.5 0 0 0 6.4.4l2.8-2.8a4.5 4.5 0 0 0-6.4-6.4l-1.3 1.3" />
            <path d="M14 10.5a4.5 4.5 0 0 0-6.4-.4l-2.8 2.8a4.5 4.5 0 0 0 6.4 6.4l1.3-1.3" />
          </svg>
          Share Link
        </button>
        <button
          type="button"
          role="tab"
          class:active={shareMode === "nearby"}
          aria-selected={shareMode === "nearby"}
          onclick={() => selectShareMode("nearby")}
        >
          {@render wifiIcon()}
          Nearby
        </button>
      </div>

      <div class="invite-roles" role="radiogroup" aria-label="Invite type">
        {#each [true, false] as mutual (mutual)}
          <button
            type="button"
            role="radio"
            class="invite-role"
            class:selected={inviteMutual === mutual}
            aria-checked={inviteMutual === mutual}
            disabled={inviteMinting || pairCodeBusy}
            onclick={() => handleInviteRoleChange(mutual)}
          >
            <span class="invite-role-radio" aria-hidden="true"></span>
            <span class="invite-role-text">
              {#if mutual}
                <span class="invite-role-title">
                  Mutual Circle <span class="invite-role-badge">Recommended</span>
                </span>
                <span class="invite-role-for">For your devices &amp; close friends</span>
                <span class="invite-role-desc">Both devices share models and can pool GPUs in one step.</span>
              {:else}
                <span class="invite-role-title">One-Way Guest</span>
                <span class="invite-role-desc">They can use your models; you don't run jobs on their device.</span>
              {/if}
            </span>
          </button>
        {/each}
      </div>

      {#if shareMode === "code"}
        {@const countdown = pairCode ? pairCountdownLabel(pairCode.expires_at, nowMs) : null}
        {@const attempts = pairAttemptsLabel(pairCode?.attempts_remaining)}
        <div class="invite-link-block" class:minting={pairCodeBusy}>
          <div class="pair-code mono selectable" aria-label="Spoken pairing code">
            {pairCode?.code ?? "··· ····· ·····"}
          </div>
          <div class="invite-meta">
            {#if pairCodeBusy}
              Creating a {inviteMutual ? "Mutual Circle" : "One-Way Guest"} code…
            {:else if pairCode && !codeCompleted && !codeEnded}
              One-time code{#if countdown}{" · "}{countdown} left{/if}{#if attempts}{" · "}{attempts}{/if}
            {/if}
          </div>
        </div>
        <p class="row-help invite-hint">
          Read it to them, on a call is fine. They type it into Join a Circle. It works once, for 5
          minutes, and only someone with the code can finish the encrypted handshake.
        </p>
        {#if pairCodeError}
          <div class="modal-error" role="alert">{pairCodeError}</div>
        {/if}
        {#if pairCode && !pairCodeBusy}
          {#if codeCompleted}
            <div class="invite-live connected" role="status">
              <svg class="invite-live-icon" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="m5 10.5 3.2 3.2L15 7" />
              </svg>
              <span>
                <strong>{pairCode.mutual_granted ? "Connected! Mutual Circle active" : "Guest connected!"}</strong>
                <span class="invite-live-sub">
                  {pairCode.peer_label?.trim()
                    ? nearbyDeviceName(pairCode.peer_label, pairCode.peer_fingerprint)
                    : pairCode.peer_id
                      ? peerFriendlyName(pairCode.peer_id)
                      : "Their device"}
                  {pairCode.mutual_granted
                    ? "joined — you both share models and can pool GPUs."
                    : "joined — they can use your models."}
                </span>
              </span>
            </div>
          {:else if codeEnded}
            <div class="invite-live expired" role="status">
              {pairCodeGone
                ? "This code is no longer active."
                : pairFailureMessage(codeExpiredHere ? { state: "expired" } : pairCode, "inviter")}
            </div>
          {:else}
            <div class="invite-live waiting" role="status" aria-live="polite">
              <span class="invite-live-dot" aria-hidden="true"></span>
              Waiting for them to enter the code…
            </div>
            {#if pairPollError}
              <p class="row-help invite-hint">Can't check the code's status right now ({pairPollError}).</p>
            {/if}
          {/if}
        {/if}
      {:else if shareMode === "link"}
        <div class="invite-link-block" class:minting={inviteMinting}>
          <div class="invite-box mono selectable" aria-label="Invite link">{shareLink}</div>
          <div class="invite-meta">
            {#if inviteMinting}
              Creating a {inviteMutual ? "Mutual Circle" : "One-Way Guest"} link…
            {:else}
              One-time link · {inviteExpiry ?? "valid for 30 minutes"}
            {/if}
          </div>
        </div>
        <p class="row-help invite-hint">
          {#if hasUniversalLink}
            Works in iMessage, Slack, WhatsApp or email. The invite rides after the
            <span class="mono">#</span>, which browsers never send to phasebased.net.
          {:else}
            Clicking the link opens LUCID directly.
          {/if}
        </p>
        {#if inviteError}
          <div class="modal-error" role="alert">{inviteError}</div>
        {/if}
      {:else}
        {#if nearby && !nearby.available}
          <div class="invite-live expired" role="status">
            <span>
              <strong>{nearbyUnavailableMessage(nearby.reason)}</strong>
              <span class="invite-live-sub">Use a Spoken Code or Share Link instead.</span>
            </span>
          </div>
        {:else if visibleNearby.length > 0}
          {@render nearbyPeerList(inviteMutual, null)}
          <p class="row-help invite-hint">
            You'll both see a 6-digit code to compare before anything is shared.
          </p>
        {:else}
          <div class="invite-live waiting" role="status" aria-live="polite">
            <span class="invite-live-dot" aria-hidden="true"></span>
            {#if nearby}
              <span>
                No nearby LUCID devices found on this Wi-Fi yet — open LUCID on your other device
                <span class="invite-live-sub">Then choose Join a Circle there, or Share Invite → Nearby.</span>
              </span>
            {:else}
              Looking for LUCID devices on this Wi-Fi…
            {/if}
          </div>
        {/if}
        {#if nearby?.available}
          <p class="row-help invite-hint">
            {#if nearby.local_label}
              This device: <span class="mono">{nearby.local_label}</span> ·
            {/if}
            Nearby LUCID devices can see this one while this tab is open.
          </p>
        {/if}
        {#if nearbyError}
          <div class="modal-error" role="alert">{nearbyError}</div>
        {/if}
      {/if}

      {#if overview && !overview.status.providing_enabled}
        <p class="invite-note">
          Sharing is off on this computer: they'll join your Circle, but can't run jobs here until
          you choose Trusted Circle in Settings → Sharing.
        </p>
      {/if}

      {#if shareMode === "link"}
        {#if inviteJoined}
          <div class="invite-live connected" role="status">
            <svg class="invite-live-icon" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
              <path d="m5 10.5 3.2 3.2L15 7" />
            </svg>
            <span>
              <strong>{inviteJoined.mutual ? "Connected! Mutual Circle active" : "Guest connected!"}</strong>
              <span class="invite-live-sub">
                {peerFriendlyName(inviteJoined.peer_id)}
                {inviteJoined.mutual
                  ? "joined — you both share models and can pool GPUs."
                  : "joined — they can use your models."}
              </span>
            </span>
          </div>
        {:else if inviteExpired}
          <div class="invite-live expired" role="status">This link expired before anyone joined.</div>
        {:else}
          <div class="invite-live waiting" role="status" aria-live="polite">
            <span class="invite-live-dot" aria-hidden="true"></span>
            Waiting for device to join…
          </div>
        {/if}
      {/if}

      <div class="modal-actions">
        {#if shareMode === "code"}
          {#if codeCompleted || codeEnded || (!pairCode && pairCodeError)}
            <button disabled={pairCodeBusy} onclick={() => mintPairCode(inviteMutual)}>
              {codeCompleted ? "Pair Another" : "Generate New Code"}
            </button>
            <button class="primary" onclick={closeInviteModal}>Done</button>
          {:else}
            <button onclick={closeInviteModal}>Done</button>
            <button
              class="primary"
              disabled={pairCodeBusy || !pairCode?.code}
              onclick={() => pairCode?.code && copyText(pairCode.code, "spoken code")}
            >
              Copy Code
            </button>
          {/if}
        {:else if shareMode === "link"}
          {#if hasUniversalLink && !inviteJoined}
            <button
              type="button"
              class="ghost invite-raw-btn"
              disabled={inviteMinting || inviteExpired}
              onclick={() => activeInvite && copyText(activeInvite.invitation, "raw lucid:// link")}
            >
              Copy raw <span class="mono">lucid://</span> link
            </button>
          {/if}
          {#if inviteJoined || inviteExpired}
            <button disabled={inviteMinting} onclick={handleRefreshInvite}>
              {inviteJoined ? "Invite Another" : "Create New Link"}
            </button>
            <button class="primary" onclick={closeInviteModal}>Done</button>
          {:else}
            <button onclick={closeInviteModal}>Done</button>
            <button
              class="primary"
              disabled={inviteMinting}
              onclick={() => copyText(shareLink, "invite link")}
            >
              Copy Invite Link
            </button>
          {/if}
        {:else}
          <button class="primary" onclick={closeInviteModal}>Done</button>
        {/if}
      </div>
    </div>
  </div>
{/if}

<!-- Nearby pairing: compare 6-digit codes on both screens (stacks above Share / Join) -->
{#if sasSession}
  {@const session = sasSession}
  {@const deviceName =
    nearbyDeviceName(session.peer_label, session.peer_fingerprint) ||
    (session.peer_id ? peerFriendlyName(session.peer_id) : "Nearby device")}
  {@const ended = sasGone || (isPairSessionTerminal(session.state) && session.state !== "completed")}
  {@const sasDigits = formatSasCode(session.sas_code)}
  {@const responderChoice =
    session.role === "responder" && session.mutual_requested && session.state === "awaiting_confirm" && !ended}
  <!-- While the responder chooses, the badge shows what approving makes; otherwise what was asked. -->
  {@const sasMutual = responderChoice ? sasAcceptsMutual(session, sasAcceptMutual, clientOnlyMode) : session.mutual_requested}
  <div class="backdrop sas-layer">
    <div
      class="modal sas-sheet"
      role="dialog"
      aria-modal="true"
      aria-labelledby="sas-sheet-title"
      aria-describedby="sas-sheet-desc"
    >
      <div class="modal-head">
        <h2 id="sas-sheet-title">Confirm Nearby Pairing</h2>
        {@render modalCloseBtn(() => void handleSasCancel(), sasBusy)}
      </div>

      <div class="sas-device">
        <span class="nearby-icon" aria-hidden="true">{@render laptopIcon()}</span>
        <span class="nearby-text">
          <span class="nearby-label">{deviceName}</span>
          <span class="nearby-sub">
            {#if session.peer_fingerprint}<span class="mono">{session.peer_fingerprint}</span>{" · "}{/if}{session.role === "initiator"
              ? "You asked to pair"
              : "Wants to pair with this device"}
          </span>
        </span>
      </div>

      {#if ended}
        <div class="invite-live expired" role="alert" id="sas-sheet-desc">
          {sasGone ? "This pairing request is no longer active." : pairFailureMessage(session, "nearby")}
        </div>
      {:else if session.state === "waiting_peer"}
        <div class="invite-live waiting" role="status" aria-live="polite" id="sas-sheet-desc">
          <span class="invite-spinner" aria-hidden="true"></span>
          Waiting for {deviceName} to respond…
        </div>
      {:else}
        <div
          class="sas-code mono"
          class:dim={session.state === "waiting_remote_confirm"}
          role="img"
          aria-label={`Pairing code ${sasDigits.replace(/\s/g, "").split("").join(" ")}`}
        >
          {sasDigits}
        </div>
        <p class="sas-sub" id="sas-sheet-desc">
          Check that the exact same 6 digits appear on the other device.
        </p>
        <div class="sas-role">
          <span class="sas-role-badge" class:mutual={sasMutual}>
            {sasMutual ? "Mutual Circle — share both ways" : "One-Way Guest"}
          </span>
          {#if !responderChoice}
            <span class="row-help">
              {#if session.mutual_requested}
                Both devices share models and can pool GPUs.
              {:else if session.role === "initiator"}
                They can use your models; you don't run jobs on their device.
              {:else}
                You can use their models; they don't run jobs on this device.
              {/if}
            </span>
          {/if}
        </div>
        {#if responderChoice}
          {#if clientOnlyMode}
            <p class="row-help join-consent-note">
              This device is in client mode, so it pairs as a One-Way Guest: it uses their models but
              can't share back.
            </p>
          {:else}
            <label class="join-consent">
              <input type="checkbox" bind:checked={sasAcceptMutual} disabled={sasBusy} />
              <span>
                <span class="join-consent-title">Also share my models &amp; GPU back</span>
                <span class="row-help">
                  They asked to share both ways. Leave this unticked to pair as a One-Way Guest: you use
                  their models, and they don't run jobs on this device.
                </span>
              </span>
            </label>
          {/if}
        {/if}
        {#if session.state === "waiting_remote_confirm"}
          <div class="invite-live waiting" role="status" aria-live="polite">
            <span class="invite-live-dot" aria-hidden="true"></span>
            Waiting for the other device to confirm…
          </div>
        {/if}
      {/if}

      {#if sasError}
        <div class="modal-error" role="alert">{sasError}</div>
      {/if}

      <div class="modal-actions">
        {#if ended}
          <button class="primary" onclick={closeSasSheet}>Close</button>
        {:else if session.state === "awaiting_confirm"}
          <button onclick={() => void handleSasCancel()} disabled={sasBusy}>Cancel</button>
          <button class="primary" onclick={() => void handleSasDecision(true)} disabled={sasBusy}>
            {sasBusy ? "Approving…" : "Codes Match — Approve"}
          </button>
        {:else}
          <button onclick={() => void handleSasCancel()} disabled={sasBusy}>
            {sasBusy ? "Cancelling…" : "Cancel"}
          </button>
        {/if}
      </div>
    </div>
  </div>
{/if}

{#snippet wifiIcon()}
  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <path d="M5 12.5a10 10 0 0 1 14 0" />
    <path d="M2 9a15 15 0 0 1 20 0" />
    <path d="M8.5 16a5 5 0 0 1 7 0" />
    <path d="M12 19.5h.01" />
  </svg>
{/snippet}

{#snippet laptopIcon()}
  <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
    <rect x="4" y="5" width="16" height="11" rx="1.8" />
    <path d="M2.5 19h19" />
  </svg>
{/snippet}

<!-- Nearby LUCID devices with a Pair button; `mutual` is the role Pair requests. -->
{#snippet nearbyPeerList(mutual: boolean, pairBlockedReason: string | null)}
  <ul class="nearby-list">
    {#each visibleNearby as peer (peer.peer_id)}
      <li class="nearby-row">
        <span class="nearby-icon" aria-hidden="true">{@render laptopIcon()}</span>
        <span class="nearby-text">
          <span class="nearby-label">{nearbyDeviceName(peer.label, peer.fingerprint) || "LUCID"}</span>
          <span class="nearby-sub">
            <span class="mono">{peer.fingerprint}</span>{#if peer.enrollment_direction === "outbound"}{" · "}One-way today · you use theirs{:else if peer.enrollment_direction === "inbound"}{" · "}One-way today · they use yours{/if}
          </span>
        </span>
        <button
          type="button"
          class="primary nearby-pair-btn"
          disabled={nearbyPairingPeerId !== null || sasSession !== null || pairBlockedReason !== null}
          title={pairBlockedReason ?? (mutual ? "Pair as a Mutual Circle" : "Pair as a One-Way Guest")}
          aria-label={`Pair with ${peer.label}`}
          onclick={() => handleNearbyPair(peer, mutual)}
        >
          {nearbyPairingPeerId === peer.peer_id ? "Pairing…" : "Pair"}
        </button>
      </li>
    {/each}
  </ul>
{/snippet}

{#snippet connectionList(
  peers: PeerEntry[] | null | undefined,
  enrolledPeers: string[] | null | undefined = null,
  editableLabels = false,
)}
  {#if !peers && !(enrolledPeers && enrolledPeers.length > 0)}
    <p class="row-help">Connection details unavailable.</p>
  {:else}
    {@const connectedList = peers ?? []}
    {@const connectedTrustedMap = new Map(
      connectedList.filter((p) => p.authorized === true).map((p) => [p.peer_id, p]),
    )}
    {@const trustedPeers = [
      ...[...connectedTrustedMap.values()].map((p) => ({ ...p, online: true })),
      ...(enrolledPeers ?? [])
        .filter((id) => !connectedTrustedMap.has(id))
        .map((peer_id) => ({
          peer_id,
          path: null,
          authorized: true,
          enrollment_direction: undefined,
          online: false,
        })),
    ]}
    {@const meshPeers = connectedList.filter((p) => p.authorized !== true)}
    {@const labels = overview?.status.peer_labels ?? {}}
    <div class="peer-group">
      <div class="peer-group-head">
        <span class="peer-group-icon" aria-hidden="true">
          <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round">
            <path d="M9 12.75 11.25 15 15 9.75m-3-7.036A11.959 11.959 0 0 1 3.598 6 11.99 11.99 0 0 0 3 9.749c0 5.592 3.824 10.29 9 11.623 5.176-1.332 9-6.03 9-11.622 0-1.31-.21-2.571-.598-3.751h-.152c-3.196 0-6.1-1.248-8.25-3.285Z" />
          </svg>
        </span>
        <h4 class="row-label">Your Trusted Circle ({trustedPeers.length})</h4>
      </div>
      {#if trustedPeers.length === 0}
        <p class="row-help">
          No trusted circle devices enrolled yet. Use Share Invite or Join Invite to pair your devices.
        </p>
      {:else}
        <ul class="peer-list connection-list">
          {#each trustedPeers as peer (peer.peer_id)}
            {@const peerMeta = peerMetadataFor(peer.peer_id)}
            {@const hwChip = peerHardwareChip(peer.peer_id)}
            {@const friendly = labels[peer.peer_id] || peerMeta?.device_name || null}
            <li class="peer-row trusted-row">
              <div class="peer-identity">
                {#if editableLabels}
                  <input
                    type="text"
                    class="device-label-input"
                    placeholder={peerDisplayPlaceholder(peer.peer_id)}
                    value={peerLabelsDraft[peer.peer_id] ?? ""}
                    oninput={(e) => {
                      peerLabelsDraft = {
                        ...peerLabelsDraft,
                        [peer.peer_id]: e.currentTarget.value,
                      };
                    }}
                    disabled={savingPeerLabels}
                    aria-label="Friendly device name"
                  />
                  <span class="mono peer-id-sub">{shortPeerId(peer.peer_id)}</span>
                {:else if friendly}
                  <span class="peer-friendly">{friendly}</span>
                  <span class="mono peer-id-sub">{shortPeerId(peer.peer_id)}</span>
                {:else}
                  <span class="mono">{shortPeerId(peer.peer_id)}</span>
                {/if}
              </div>
              <span class="peer-badges">
                {#if hwChip}
                  <span class="chip">{hwChip}</span>
                {/if}
                {#if peer.enrollment_direction === "outbound_only"}
                  <span class="chip warn" title="You hold an invite from this device, but it does not have yours yet.">One-way · Share return invite</span>
                  {#if !clientOnlyMode}
                    <button
                      type="button"
                      class="chip return-invite-btn"
                      disabled={busy}
                      onclick={handleSendReturnInvite}
                      title="Create a Mutual Circle invite to send to this device"
                    >
                      Send Return Invite
                    </button>
                  {/if}
                {:else if peer.enrollment_direction === "inbound_only"}
                  <span class="chip warn" title="This device can call yours; ask its owner to share an invite back.">One-way · Needs their invite</span>
                {:else}
                  <span class="chip sharing">Circle authorized</span>
                {/if}
                {#if peer.online}
                  <span class="chip">{connectionPathLabel(peer.path)}</span>
                {:else}
                  <span class="chip">Offline</span>
                {/if}
                <button
                  type="button"
                  class="chip"
                  disabled={revokingPeerId === peer.peer_id}
                  onclick={() => handleRevokePeer(peer.peer_id)}
                  onblur={() => {
                    if (confirmRevokePeerId === peer.peer_id) confirmRevokePeerId = null;
                  }}
                  title="Revoke Trusted Circle access for this device"
                >
                  {revokingPeerId === peer.peer_id
                    ? "Revoking…"
                    : confirmRevokePeerId === peer.peer_id
                      ? "Confirm revoke"
                      : "Revoke"}
                </button>
              </span>
            </li>
          {/each}
        </ul>
      {/if}
    </div>

    <details class="mesh-disclosure">
      <summary class="mesh-summary">
        <svg class="mesh-chevron" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="m7.5 5 5 5-5 5" />
        </svg>
        <span>Relay &amp; mesh connections ({meshPeers.length})</span>
      </summary>
      <p class="row-help mesh-note">
        Bootstrap relay and DHT transport peers only — they cannot access your GPU, prompts, or models.
      </p>
      {#if meshPeers.length > 0}
        <ul class="peer-list connection-list">
          {#each meshPeers as peer (peer.peer_id)}
            <li class="peer-row">
              <span class="mono">{shortPeerId(peer.peer_id)}</span>
              <span class="peer-badges">
                <span class="chip">
                  {peer.authorized === false ? "Transport only" : "Unverified"}
                </span>
                <span class="chip">{connectionPathLabel(peer.path)}</span>
              </span>
            </li>
          {/each}
        </ul>
      {:else}
        <p class="row-help">No relay or mesh connections active.</p>
      {/if}
    </details>
  {/if}
{/snippet}

<!-- Connection & Peers Modal -->
{#if showPeersModal && overview}
  {@const poolBytes = overview.pool?.total_pool_bytes ?? 0}
  {@const connLabel = statusPillText(
    overview.status.state,
    overview.status.peer_count,
    overview.status.paused_reason,
    overview.status.authorized_peer_count,
  )}
  <div class="backdrop">
    <div class="modal peers-modal" role="dialog" aria-modal="true" aria-labelledby="peers-title">
      <div class="modal-head">
        <div class="conn-modal-title-wrap">
          <span
            class="dot"
            class:green={overview.status.state === "connected" && !overview.status.paused_reason}
            class:amber={Boolean(overview.status.paused_reason)}
          ></span>
          <h2 id="peers-title">Connection &amp; Peers</h2>
        </div>
        {@render modalCloseBtn(() => (showPeersModal = false))}
      </div>

      <section class="card compact conn-summary-card">
        <div class="conn-summary-grid">
          <div class="conn-stat">
            <span class="conn-stat-label">Status</span>
            <strong class="conn-stat-value">{connLabel}</strong>
          </div>
          <div class="conn-stat">
            <span class="conn-stat-label">Path</span>
            <strong class="conn-stat-value">
              {overview.status.tor_socks5_active
                ? "Tor SOCKS5 (fail-closed)"
                : connectionPathLabel(overview.status.active_path)}
            </strong>
          </div>
          <div class="conn-stat">
            <span class="conn-stat-label">Trusted Circle</span>
            <strong class="conn-stat-value">
              {overview.status.authorized_peer_count ?? 0} authorized · {overview.peers?.length ?? 0} connected
            </strong>
          </div>
          <div class="conn-stat">
            <span class="conn-stat-label">Ready Models</span>
            <strong class="conn-stat-value">
              {chatModels.length} ready{#if poolBytes > 0} · {formatPoolMemory(poolBytes)} pool{/if}
            </strong>
          </div>
        </div>
        <div class="conn-meta-row">
          <span>{deviceEnrollment}</span>
          {#if overview.status.api_address}
            <span class="mono">{overview.status.api_address}</span>
          {/if}
        </div>
      </section>

      {#if peerLabelsError}
        <div class="modal-error" role="alert">{peerLabelsError}</div>
      {/if}
      <section class="connection-section">
        {@render connectionList(overview.peers, overview.enrolled_peers, true)}
      </section>
      <div class="modal-actions">
        {#if trustedCircleDevices.length > 0}
          <button
            onclick={handleSavePeerLabels}
            disabled={savingPeerLabels}
          >
            {savingPeerLabels ? "Saving…" : "Save Names"}
          </button>
        {/if}
        <button class="primary" onclick={() => (showPeersModal = false)}>Close</button>
      </div>
    </div>
  </div>
{/if}

<!-- Trusted-Circle Cluster Modal -->
{#if showClusterModal}
  <div class="backdrop">
    <div class="modal wide cluster-modal" role="dialog" aria-modal="true" aria-labelledby="cluster-title">
      <div class="modal-head">
        <h2 id="cluster-title">Trusted-Circle Cluster</h2>
        {@render modalCloseBtn(handleCloseCluster)}
      </div>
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
                    <span>
                      · This Device:
                      {#if clusterExcludeLocal && item.local_slices === 0}
                        Excluded (coordinator only)
                      {:else}
                        {formatSliceCount(item.local_slices)}
                      {/if}
                    </span>
                  </div>

                  {#if item.helpers.length > 0}
                    <div class="quorum-helpers">
                      {#each item.helpers as helper (helper.label)}
                        <span
                          class="chip"
                          class:sharing={helper.status === "online"}
                          class:warn={helper.status === "stale" || helper.status === "update_required" || helper.status === "in_use"}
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

          <div class="toggle-row">
            <div>
              <div class="row-label">Slice Distribution</div>
              <p class="row-help">
                {#if clusterSpreadMode === "spread"}
                  Spreads active model slices across this device and online circle GPUs.
                {:else}
                  Fills one GPU at a time, from the top of the helper list below.
                {/if}
              </p>
            </div>
            <div class="theme-segmented" role="radiogroup" aria-label="Slice Distribution">
              <button
                type="button"
                class="theme-seg-btn"
                class:active={clusterSpreadMode === "local_first"}
                role="radio"
                aria-checked={clusterSpreadMode === "local_first"}
                disabled={savingClusterPolicy || busy}
                onclick={() => handleSpreadModeChange("local_first")}
              >
                Fill in Order
              </button>
              <button
                type="button"
                class="theme-seg-btn"
                class:active={clusterSpreadMode === "spread"}
                role="radio"
                aria-checked={clusterSpreadMode === "spread"}
                disabled={savingClusterPolicy || busy}
                onclick={() => handleSpreadModeChange("spread")}
              >
                Spread Across GPUs
              </button>
            </div>
          </div>

          <div class="divider compact-divider"></div>

          <div class="toggle-row">
            <div>
              <div class="row-label">Pause GPU slicing on cellular / relayed links</div>
              <p class="row-help">
                Automatically falls back to local models when roaming off LAN or direct paths to avoid slow relay transfers.
              </p>
            </div>
            <button
              type="button"
              role="switch"
              aria-checked={clusterPauseOnRelayed}
              aria-label="Pause GPU slicing on cellular or relayed links"
              class="hig-switch"
              class:on={clusterPauseOnRelayed}
              disabled={savingClusterPolicy || busy}
              onclick={() => handleTogglePauseOnRelayed(!clusterPauseOnRelayed)}
            >
              <span class="hig-switch-knob"></span>
            </button>
          </div>

          <div class="divider compact-divider"></div>

          <div class="toggle-row">
            <div>
              <div class="row-label">Exclude this device from GPU pool (helpers only)</div>
              <p class="row-help">
                Run all transformer layers strictly on online helpers so you can test the cluster without this machine’s GPU (keeps only the tiny coordinator output head here).
              </p>
            </div>
            <button
              type="button"
              role="switch"
              aria-checked={clusterExcludeLocal}
              aria-label="Exclude this device from GPU pool"
              class="hig-switch"
              class:on={clusterExcludeLocal}
              disabled={savingClusterPolicy || busy}
              onclick={() => handleToggleExcludeLocal(!clusterExcludeLocal)}
            >
              <span class="hig-switch-knob"></span>
            </button>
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
            {#if clusterHelperCandidates.length > 0}
              {#if clusterSpreadMode === "spread"}
                Every GPU takes a share. The order decides which join first when a model has fewer
                slices than you have GPUs.
              {:else}
                The top GPU fills up first. Drag to change the order.
              {/if}
            {/if}
          </p>
          {#if clusterHelperCandidates.length === 0}
            <p class="row-help">
              No authorized circle devices connected yet. Use Join Invite or Share Invite to pair
              your other machines first.
            </p>
          {:else}
            <ul
              class="peer-list connection-list gpu-order-list"
              ondragover={(event) => {
                // Gaps between rows accept the drop too.
                if (draggedGpu) event.preventDefault();
              }}
              ondrop={handleGpuDrop}
            >
              {#each gpuOrder as id, index (id)}
                {@const peer = clusterHelperCandidates.find((entry) => entry.peer_id === id)}
                <li
                  class="peer-row"
                  class:gpu-dragging={draggedGpu === id}
                  id="gpu-order-{id}"
                  ondragover={(event) => handleGpuDragOver(event, id)}
                >
                  <!-- svelte-ignore a11y_no_static_element_interactions (the buttons beside it do the same) -->
                  <span
                    class="gpu-grip"
                    draggable={!busy}
                    title="Drag to reorder"
                    aria-hidden="true"
                    ondragstart={(event) => handleGpuDragStart(event, id)}
                    ondragend={handleGpuDragEnd}
                  >⠿</span>
                  <span class="gpu-position">
                    {activeGpuOrder.includes(id) ? activeGpuOrder.indexOf(id) + 1 : "–"}
                  </span>
                  {#if peer}
                    {@const hwChip = peerHardwareChip(peer.peer_id)}
                    {@const hint = peerStatusHint(peer.peer_id, peer.path != null)}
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
                        placeholder={peerDisplayPlaceholder(peer.peer_id)}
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
                      {#if hwChip}
                        <span class="chip">{hwChip}</span>
                      {/if}
                      {#if hint}
                        <span class="chip" class:warn={hint.tone === "warn"} class:danger={hint.tone === "danger"}>{hint.text}</span>
                        {#if hint.text === "Needs reciprocal invite"}
                          <button
                            type="button"
                            class="chip return-invite-btn"
                            disabled={busy}
                            onclick={handleSendReturnInvite}
                            title="Create a Mutual Circle invite to send to this device"
                          >
                            Send Return Invite
                          </button>
                        {/if}
                      {/if}
                      <span class="chip sharing">Circle authorized</span>
                      {#if peer.path}
                        <span class="chip">{connectionPathLabel(peer.path)}</span>
                      {:else}
                        <span class="chip">Offline</span>
                      {/if}
                    </span>
                  {:else}
                    <span class="gpu-this-device">{gpuName(id)}</span>
                    <span class="peer-badges">
                      {#if gpuPool?.local_backend}
                        <span class="chip">{formatBackendShort(gpuPool.local_backend)}</span>
                      {/if}
                      {#if clusterExcludeLocal}
                        <span class="chip warn">Excluded</span>
                      {/if}
                      <span class="chip sharing">This device</span>
                    </span>
                  {/if}
                  <span class="gpu-move">
                    <button
                      type="button"
                      class="ghost gpu-up"
                      disabled={busy || index === 0}
                      aria-label="Move {gpuName(id)} up"
                      onclick={() => handleMoveGpu(id, -1)}
                    >▲</button>
                    <button
                      type="button"
                      class="ghost gpu-down"
                      disabled={busy || index === gpuOrder.length - 1}
                      aria-label="Move {gpuName(id)} down"
                      onclick={() => handleMoveGpu(id, 1)}
                    >▼</button>
                  </span>
                </li>
              {/each}
            </ul>
            <p class="gpu-order-announcement" role="status" aria-live="polite">{gpuOrderAnnouncement}</p>
            {#if clusterGpuOrder.length > 0}
              <button
                type="button"
                class="ghost small"
                disabled={busy}
                onclick={() => saveGpuOrder([])}
              >
                Use automatic order
              </button>
            {/if}
            <div class="field-row" style="margin-top: 10px;">
              <label class="row-help" for="cluster-split-input">
                {#if clusterAutoSplit}
                  Manual tensor split override (turn off Auto-Split above to edit)
                {:else}
                  Manual tensor split override (overrides Auto-Split — {splitHelpers.map(gpuName).join(", ") || "helpers"}, then this device, e.g. 10,10,80)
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
              <dt>This device · usable capacity</dt>
              <dd>
                {#if gpuPool && gpuPool.local_usable_bytes > 0}
                  {formatPoolMemory(gpuPool.local_usable_bytes)}
                {:else}
                  {clusterMemory === "—" ? "Unavailable" : clusterMemory}
                {/if}
                {#if gpuPool?.local_backend || clusterStatus.local_node?.backend}
                  <span class="chip">{formatBackendShort(gpuPool?.local_backend ?? clusterStatus.local_node?.backend)}</span>
                {/if}
              </dd>
            </div>
            <div>
              <dt>Pool across eligible devices</dt>
              <dd>
                {#if gpuPool && gpuPool.total_pool_bytes > 0}
                  {formatPoolMemory(gpuPool.total_pool_bytes)}
                  <span class="chip sharing">
                    {gpuPool.online_helpers.length + 1} {gpuPool.online_helpers.length === 0 ? "device" : "devices"}
                  </span>
                {:else}
                  Unavailable
                {/if}
              </dd>
            </div>
          </dl>
          {#if !gpuPool || gpuPool.total_pool_bytes <= 0}
            <p class="row-help" id="cluster-preview-unavailable">
              Pooled memory and layer split preview need per-device capacity, which this daemon
              does not report.
            </p>
          {/if}
        </section>

        <section class="connection-section">
          <h3 class="row-label">Network connections</h3>
          {@render connectionList(clusterStatus.connected_peers, clusterStatus.enrolled_peers)}
        </section>
      {/if}

      <div class="modal-actions">
        {#if !clusterStatus && !clusterLoading}
          <button onclick={() => loadClusterStatus()}>Retry</button>
        {/if}
        <button class="primary" onclick={handleCloseCluster}>Done</button>
      </div>
    </div>
  </div>
{/if}

<!-- Settings & Safety Modal (macOS System Settings Sidebar Layout) -->
{#if showSettingsModal && overview}
  <div class="backdrop">
    <div class="modal settings-modal" role="dialog" aria-modal="true" aria-labelledby="settings-title">
      <aside class="settings-sidebar" aria-label="Settings categories">
        <div class="settings-sidebar-head">
          <h2 id="settings-title">{clientOnlyMode ? "Settings" : "Settings"}</h2>
        </div>

        <div class="settings-nav" role="tablist" aria-orientation="vertical" aria-label="Settings sections">
          <button
            type="button"
            role="tab"
            class="settings-nav-item"
            class:active={settingsTab === "general"}
            aria-selected={settingsTab === "general"}
            onclick={() => (settingsTab = "general")}
          >
            <span class="settings-nav-icon general" aria-hidden="true">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
                <circle cx="12" cy="12" r="3" />
                <path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33H9a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51 1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82V9a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1Z" />
              </svg>
            </span>
            <span class="settings-nav-label">General</span>
            {#if updateCheck?.update_available}
              <span class="settings-nav-badge" aria-label="Update available"></span>
            {/if}
          </button>

          {#if !clientOnlyMode}
            <button
              type="button"
              role="tab"
              class="settings-nav-item"
              class:active={settingsTab === "sharing"}
              aria-selected={settingsTab === "sharing"}
              onclick={() => (settingsTab = "sharing")}
            >
              <span class="settings-nav-icon sharing" aria-hidden="true">
                <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
                  <path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2" />
                  <circle cx="9" cy="7" r="4" />
                  <path d="M22 21v-2a4 4 0 0 0-3-3.87" />
                  <path d="M16 3.13a4 4 0 0 1 0 7.75" />
                </svg>
              </span>
              <span class="settings-nav-label">Sharing</span>
            </button>
          {/if}

          <button
            type="button"
            role="tab"
            class="settings-nav-item"
            class:active={settingsTab === "resources"}
            aria-selected={settingsTab === "resources"}
            onclick={() => (settingsTab = "resources")}
          >
            <span class="settings-nav-icon resources" aria-hidden="true">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
                <rect x="4" y="4" width="16" height="16" rx="2" />
                <rect x="9" y="9" width="6" height="6" />
                <path d="M9 1v3M15 1v3M9 20v3M15 20v3M20 9h3M20 14h3M1 9h3M1 14h3" />
              </svg>
            </span>
            <span class="settings-nav-label">Memory &amp; Disk</span>
          </button>

          <button
            type="button"
            role="tab"
            class="settings-nav-item"
            class:active={settingsTab === "chat"}
            aria-selected={settingsTab === "chat"}
            onclick={() => (settingsTab = "chat")}
          >
            <span class="settings-nav-icon chat" aria-hidden="true">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
                <line x1="4" y1="21" x2="4" y2="14" />
                <line x1="4" y1="10" x2="4" y2="3" />
                <line x1="12" y1="21" x2="12" y2="12" />
                <line x1="12" y1="8" x2="12" y2="3" />
                <line x1="20" y1="21" x2="20" y2="16" />
                <line x1="20" y1="12" x2="20" y2="3" />
                <line x1="2" y1="14" x2="6" y2="14" />
                <line x1="10" y1="8" x2="14" y2="8" />
                <line x1="18" y1="16" x2="22" y2="16" />
              </svg>
            </span>
            <span class="settings-nav-label">{clientOnlyMode ? "Chat" : "Chat & Engine"}</span>
          </button>

          <button
            type="button"
            role="tab"
            class="settings-nav-item"
            class:active={settingsTab === "images"}
            aria-selected={settingsTab === "images"}
            onclick={() => {
              settingsTab = "images";
              if (!overview?.status.tor_socks5_active) void refreshLumenStatus();
            }}
          >
            <span class="settings-nav-icon images" aria-hidden="true">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
                <rect x="3" y="3" width="18" height="18" rx="3" />
                <circle cx="8.5" cy="8.5" r="1.5" />
                <path d="m21 15-5-5L5 21" />
              </svg>
            </span>
            <span class="settings-nav-label">Images</span>
            {#if !overview.status.tor_socks5_active && lumenStatus.configured && lumenStatus.models.length > 0}
              <span class="settings-nav-dot ready" aria-hidden="true"></span>
            {/if}
          </button>

          <button
            type="button"
            role="tab"
            class="settings-nav-item"
            class:active={settingsTab === "about"}
            aria-selected={settingsTab === "about"}
            onclick={() => (settingsTab = "about")}
          >
            <span class="settings-nav-icon about" aria-hidden="true">
              <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
                <circle cx="12" cy="12" r="9" />
                <line x1="12" y1="16" x2="12" y2="12" />
                <line x1="12" y1="8" x2="12.01" y2="8" />
              </svg>
            </span>
            <span class="settings-nav-label">About</span>
          </button>
        </div>
      </aside>

      <div class="settings-main">
        <div class="settings-pane-header">
          <h3>
            {settingsTab === "general"
              ? "General"
              : settingsTab === "sharing"
                ? "Sharing"
              : settingsTab === "resources"
                ? "Memory & Disk"
                : settingsTab === "chat"
                  ? clientOnlyMode
                    ? "Chat"
                    : "Chat & Engine"
                  : settingsTab === "images"
                    ? "Images"
                    : "About LUCID"}
          </h3>
          {@render modalCloseBtn(() => (showSettingsModal = false))}
        </div>

        <div class="settings-body" role="tabpanel" bind:this={settingsBodyEl}>
          {#if settingsTab === "general"}
            {#if !overview.status.tor_socks5_active}
              <div class="card compact">
                <div class="toggle-row">
                  <div>
                    <label class="row-label" for="settings-device-name">Device Name</label>
                    <div class="row-help">
                      Shown to devices in your Trusted Circle (defaults to this system’s name).
                    </div>
                  </div>
                  <div class="settings-device-name-field">
                    <input
                      id="settings-device-name"
                      type="text"
                      class="device-label-input"
                      maxlength="64"
                      placeholder={overview.probe?.hardware.device_name ?? "This Device"}
                      bind:value={deviceNameDraft}
                      disabled={savingDeviceName || busy}
                      onkeydown={(e) => {
                        if (e.key === "Enter") void handleSaveDeviceName();
                      }}
                    />
                    <button
                      type="button"
                      disabled={savingDeviceName || busy}
                      onclick={() => void handleSaveDeviceName()}
                    >
                      {savingDeviceName ? "Saving…" : "Save"}
                    </button>
                  </div>
                </div>
              </div>
            {/if}

            {#if !clientOnlyMode}
              <div class="card compact">
                <div class="toggle-row">
                  <div>
                    <div class="row-label">Sharing</div>
                    <div class="row-help">
                      {sharingSnapshot ? sharingSummary(sharingSnapshot) : "Choose who can use this computer."}
                    </div>
                  </div>
                  <button type="button" onclick={() => (settingsTab = "sharing")}>Sharing…</button>
                </div>
              </div>
            {/if}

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

              <div class="divider"></div>

              <div class="toggle-row">
                <div>
                  <div class="row-label">Save chats locally</div>
                  <div class="row-help">
                    {#if chatHistoryConfig.tor_locked || overview.status.tor_socks5_active}
                      Disabled in Tor / TailsOS mode — chats stay strictly in RAM.
                    {:else if chatHistoryConfig.enabled}
                      Conversations and folders are saved privately on this device ({chatHistoryConfig.thread_count} saved).
                    {:else}
                      Off by default — chats stay in RAM unless you enable local history.
                    {/if}
                  </div>
                </div>
                <div class="settings-inline-actions">
                  <button
                    type="button"
                    disabled={savingChatHistory || chatHistoryConfig.tor_locked || Boolean(overview.status.tor_socks5_active)}
                    onclick={() => handleToggleSaveChats(!chatHistoryConfig.enabled)}
                  >
                    {chatHistoryConfig.enabled ? "On" : "Off"}
                  </button>
                  {#if !chatHistoryConfig.tor_locked && !overview.status.tor_socks5_active && chatHistoryConfig.thread_count > 0}
                    <button
                      type="button"
                      class="ghost danger-text"
                      disabled={savingChatHistory}
                      onclick={handleClearChatHistory}
                    >
                      Clear
                    </button>
                  {/if}
                </div>
              </div>
            </div>

            <div class="card compact">
              <div class="toggle-row">
                <div>
                  <div class="row-label">
                    Use Public Community Pool
                    {#if overview.status.public_ephemeral_active === true}
                      <span
                        class="chip sharing ephemeral-chip"
                        title="Public Pool traffic uses a per-session transport identity, separate from this device's Trusted Circle PeerId."
                      >
                        Ephemeral transport active · PeerId isolated
                      </span>
                    {/if}
                  </div>
                  <div class="row-help">
                    Opt in to chat on community-contributed text models when no local or Trusted Circle model is available. Prompts run pseudonymously (Public Pool · Pseudonymous); local tools and images are disabled.
                    {#if overview.status.public_consume_enabled && (overview.status.public_pool_stats?.providers_online ?? 0) > 0}
                      {@const ps = overview.status.public_pool_stats!}
                      <div class="mono" style="margin-top: 4px;">
                        {#if ps.pooled_gpu_bytes > 0}{formatPoolMemory(ps.pooled_gpu_bytes)} pooled GPU · {/if}{ps.providers_online} {ps.providers_online === 1 ? "provider" : "providers"} · {ps.models_available} {ps.models_available === 1 ? "model" : "models"}{#if ps.median_rtt_ms} · {ps.median_rtt_ms} ms ping{/if}{#if ps.avg_tok_per_s} · {ps.avg_tok_per_s.toFixed(1)} tok/s{/if}
                      </div>
                    {/if}
                  </div>
                </div>
                <button
                  type="button"
                  disabled={busy}
                  onclick={() =>
                    handleTogglePolicy(
                      { public_consume_enabled: !overview?.status.public_consume_enabled },
                      overview?.status.public_consume_enabled
                        ? "Public Community Pool disabled"
                        : "Public Community Pool enabled (pseudonymous, text-only)"
                    )}
                >
                  {overview.status.public_consume_enabled ? "On" : "Off"}
                </button>
              </div>
              <!-- An engine that doesn't report this setting doesn't have it. -->
              {#if overview.status.public_consume_enabled && overview.status.public_consume_apps_enabled !== undefined}
                <div class="divider"></div>
                <div class="toggle-row">
                  <div>
                    <div class="row-label" id="public-apps-label">Let other apps use the Public Pool</div>
                    <div class="row-help">
                      Apps such as Open WebUI then also list community models, with names that start with <span class="mono">public-pool/</span>. A volunteer's computer can read what you send to those models. All other model names stay on this computer and your Trusted Circle.
                    </div>
                  </div>
                  <button
                    type="button"
                    aria-labelledby="public-apps-label"
                    aria-pressed={overview.status.public_consume_apps_enabled}
                    disabled={busy}
                    onclick={() =>
                      handleTogglePolicy(
                        { public_consume_apps_enabled: !overview?.status.public_consume_apps_enabled },
                        overview?.status.public_consume_apps_enabled
                          ? "Public Pool models are hidden from other apps"
                          : "Other apps can now choose Public Pool models"
                      )}
                  >
                    {overview.status.public_consume_apps_enabled ? "On" : "Off"}
                  </button>
                </div>
              {/if}
              {#if !clientOnlyMode}
                <div class="row-help">
                  Contributing this computer to the Public Pool is in
                  <button type="button" class="link-btn" onclick={() => (settingsTab = "sharing")}>Settings → Sharing</button>.
                </div>
              {/if}
            </div>

            <div class="card compact" aria-labelledby="bridged-studios-label">
              <div class="toggle-row">
                <div>
                  <div class="row-label" id="bridged-studios-label">Bridged Local Studios</div>
                  <div class="row-help">
                    {#if overview.status.tor_socks5_active}
                      Unavailable in Tor SOCKS5 mode.
                    {:else if capabilityCatalogError}
                      This engine version doesn’t report bridged capabilities yet.
                    {:else if capabilityCatalog && capabilityCatalog.bridged_providers.length > 0}
                      Apps on this device sharing their ready engines with LUCID over an authenticated local bridge. Your Trusted Circle can use them; the Public Pool only when each app allows it.
                    {:else if capabilityCatalog}
                      No local studios connected. Apps like Racksworth can share their ready image, audio, 3D, video and music engines from their own Sharing settings.
                    {:else}
                      Checking for connected studios…
                    {/if}
                  </div>
                </div>
                {#if !overview.status.tor_socks5_active}
                  <button
                    type="button"
                    class="ghost"
                    disabled={capabilityCatalogLoading}
                    onclick={loadCapabilityCatalog}
                  >
                    {capabilityCatalogLoading ? "Checking…" : "Refresh"}
                  </button>
                {/if}
              </div>
              {#if !overview.status.tor_socks5_active && capabilityCatalog && capabilityCatalog.bridged_providers.length > 0}
                <ul class="studio-pills">
                  {#each capabilityCatalog.bridged_providers as provider (provider.provider_id)}
                    <li class="studio-pill" title={`${provider.provider_name} · ${heartbeatAge(provider.last_heartbeat_ms)}`}>
                      <span class="studio-dot" aria-hidden="true"></span>
                      <span class="studio-name">{provider.provider_name}</span>
                      <span class="studio-count">
                        · {provider.capability_count} {provider.capability_count === 1 ? "capability" : "capabilities"} shared
                      </span>
                    </li>
                  {/each}
                </ul>
              {/if}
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

            {#if clientOnlyMode && !overview.status.tor_socks5_active}
              <div class="card compact">
                <div class="toggle-row">
                  <div>
                    <div class="row-label">Advanced Node View</div>
                    <div class="row-help">
                      Show the technical models list, loopback API address, and activity monitor.
                    </div>
                  </div>
                  <button
                    onclick={() => {
                      showAdvancedConsole = !showAdvancedConsole;
                      showSettingsModal = false;
                    }}
                  >
                    {showAdvancedConsole ? "Back to Simple Chat" : "Open Node Console"}
                  </button>
                </div>
              </div>
            {/if}
          {:else if settingsTab === "sharing"}
            {#if clientOnlyMode || !sharingSnapshot}
              <div class="card compact">
                <div class="row-label">This device runs in client mode</div>
                <div class="row-help">It uses your Circle's models but can't share its own.</div>
              </div>
            {:else}
              {@const audience = sharingAudience(sharingSnapshot)}
              {@const publicOn = Boolean(overview.status.public_donate_enabled)}
              {@const sharingPaused = sharingSnapshot.paused && audience !== "private"}
              <section class="card compact share-audience" aria-labelledby="share-audience-title">
                <h4 class="share-audience-title" id="share-audience-title">Who can use this computer?</h4>
                <div class="share-truth-row">
                  <span
                    class="share-truth-pill"
                    class:live={audience !== "private" && !sharingPaused}
                    class:paused={sharingPaused}
                    role="status"
                  >
                    {sharingSummary(sharingSnapshot)}
                  </span>
                  {#if sharingPaused}
                    <button
                      type="button"
                      disabled={busy}
                      onclick={() => handleTogglePolicy({ manual_pause: false }, "Providing resumed")}
                    >
                      Resume
                    </button>
                  {/if}
                </div>

                <div class="audience-list" role="radiogroup" aria-labelledby="share-audience-title">
                  <div class="audience-option" class:selected={audience === "private"}>
                    <button
                      type="button"
                      role="radio"
                      class="audience-select"
                      aria-checked={audience === "private"}
                      disabled={busy}
                      onclick={handleChoosePrivate}
                    >
                      <span class="audience-icon" aria-hidden="true">
                        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
                          <rect x="4" y="10" width="16" height="11" rx="2" />
                          <path d="M8 10V7a4 4 0 0 1 8 0v3" />
                        </svg>
                      </span>
                      <span class="audience-text">
                        <span class="audience-name">Private <span class="audience-meta">Just this device</span></span>
                        <span class="audience-desc">
                          Nobody else runs jobs here: Circle sharing and Public Pool donation turn off.
                          You can still chat with your Circle's models.
                        </span>
                      </span>
                      <span class="audience-radio" aria-hidden="true"></span>
                    </button>
                  </div>

                  <div class="audience-option" class:selected={audience === "circle"}>
                    <button
                      type="button"
                      role="radio"
                      class="audience-select"
                      aria-checked={audience === "circle"}
                      disabled={busy}
                      onclick={handleChooseCircle}
                    >
                      <span class="audience-icon" aria-hidden="true">
                        <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
                          <path d="M16 21v-2a4 4 0 0 0-4-4H6a4 4 0 0 0-4 4v2" />
                          <circle cx="9" cy="7" r="4" />
                          <path d="M22 21v-2a4 4 0 0 0-3-3.87" />
                          <path d="M16 3.13a4 4 0 0 1 0 7.75" />
                        </svg>
                      </span>
                      <span class="audience-text">
                        <span class="audience-name">
                          Trusted Circle <span class="audience-meta">Your devices &amp; people you invite</span>
                        </span>
                        <span class="audience-desc">
                          One switch shares this computer's chosen models and spare GPU with your Circle,
                          within your Memory &amp; Disk limits (Auto unless you set them). Never turns on the
                          Public Pool.
                        </span>
                      </span>
                      <span class="audience-radio" aria-hidden="true"></span>
                    </button>
                    {#if audience === "circle"}
                      <div class="audience-actions">
                        <button type="button" class="ghost" onclick={handleOpenModelsFromSettings}>
                          {sharingSnapshot.sharedModelCount > 0 ? "Change shared models…" : "Choose models to share…"}
                        </button>
                        <button type="button" class="ghost" disabled={busy} onclick={() => handleCreateInvite(true)}>
                          Invite a device…
                        </button>
                      </div>
                    {/if}
                  </div>
                </div>

                <div class="audience-option public" class:selected={publicOn}>
                  <div class="audience-select static">
                    <span class="audience-icon" aria-hidden="true">
                      <svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round" stroke-linejoin="round">
                        <circle cx="12" cy="12" r="9" />
                        <path d="M3 12h18M12 3a14 14 0 0 1 0 18M12 3a14 14 0 0 0 0 18" />
                      </svg>
                    </span>
                    <span class="audience-text">
                      <span class="audience-name" id="public-donate-label">
                        Public Community Pool <span class="audience-optin">Opt-in · off by default</span>
                      </span>
                      <span class="audience-desc" id="public-donate-help">
                        Share approved whole-model text capacity with the public pool when idle. Your own
                        chats and Trusted Circle always preempt public requests.
                        {#if !publicOn && audience !== "circle"}
                          Choose Trusted Circle first.
                        {/if}
                      </span>
                    </span>
                    <button
                      type="button"
                      role="switch"
                      class="audience-switch"
                      class:on={publicOn}
                      aria-checked={publicOn}
                      aria-labelledby="public-donate-label"
                      aria-describedby="public-donate-help"
                      disabled={busy || (!publicOn && audience !== "circle")}
                      onclick={handleTogglePublicDonate}
                    >
                      {publicOn ? "On" : "Off"}
                    </button>
                  </div>
                </div>
              </section>

              <details class="card compact fine-tune">
                <summary class="fine-tune-summary">
                  <svg class="mesh-chevron" viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                    <path d="m7.5 5 5 5-5 5" />
                  </svg>
                  <span class="fine-tune-title">Fine-tune Circle sharing</span>
                  <span class="fine-tune-meta">Models · memory · GPU pooling · images · battery</span>
                </summary>
                <div class="fine-tune-body">
                  <div class="toggle-row">
                    <div>
                      <div class="row-label">Shared models</div>
                      <div class="row-help">
                        {#if sharingSnapshot.sharedModelCount === 0}
                          None chosen yet. Pick which models your Circle can use.
                        {:else}
                          {sharingSnapshot.sharedModelCount}
                          {sharingSnapshot.sharedModelCount === 1 ? "model" : "models"} shared{#if sharingSnapshot.sharedModelSize} ({sharingSnapshot.sharedModelSize}){/if}.
                        {/if}
                      </div>
                    </div>
                    <button type="button" onclick={handleOpenModelsFromSettings}>Models…</button>
                  </div>

                  <div class="divider"></div>

                  <div class="toggle-row">
                    <div>
                      <div class="row-label">Memory &amp; disk limits</div>
                      <div class="row-help">
                        Memory {overview.status.cluster_helper_budget_bytes
                          ? formatBytes(overview.status.cluster_helper_budget_bytes)
                          : "Auto"} · Disk {overview.status.disk_budget_bytes
                          ? formatBytes(overview.status.disk_budget_bytes)
                          : "Auto"}
                      </div>
                    </div>
                    <button type="button" onclick={() => (settingsTab = "resources")}>Memory &amp; Disk…</button>
                  </div>

                  <div class="divider"></div>

                  <div class="toggle-row">
                    <div>
                      <div class="row-label">GPU pooling (Cluster)</div>
                      <div class="row-help">
                        {overview.status.cluster_enabled ? "On" : "Off"} · split large models across your Circle's GPUs.
                      </div>
                    </div>
                    <button type="button" onclick={handleOpenClusterFromSettings}>Cluster…</button>
                  </div>

                  {#if !overview.status.tor_socks5_active}
                    <div class="divider"></div>

                    <div class="toggle-row">
                      <div>
                        <div class="row-label">Image generation</div>
                        <div class="row-help">
                          Image GPU sharing is {lumenStatus.share_images ? "on" : "off"} · set separately from text.
                        </div>
                      </div>
                      <button
                        type="button"
                        onclick={() => {
                          settingsTab = "images";
                          void refreshLumenStatus();
                        }}
                      >
                        Images…
                      </button>
                    </div>
                  {/if}

                  <div class="divider"></div>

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
              </details>

              {#if publicOn && !overview.status.tor_socks5_active}
                <!-- Only a daemon that reports this setting accepts it. -->
                {@const bridgedDonationSupported = typeof overview.status.public_donate_bridged_capabilities === "boolean"}
                <div class="card compact" aria-label="Public Pool options">
                  <div class="toggle-row">
                    <div>
                      <div class="row-label" id="cluster-donate-label">Share Pooled Cluster Models to Public Pool</div>
                      <div class="row-help" id="cluster-donate-help">
                        When this device coordinates a Trusted Circle cluster, offer its pooled model to the Public Pool as one whole-model provider while that model is warm and loaded in your cluster (so public users cannot trigger cold multi-GPU loads or evict your active model). Your coordinator is the single front door: strangers never reach <span class="mono">ggml-rpc</span> or your helper devices, and every reply carries one receipt signed by this device. Off by default.
                        {#if overview.status.public_donate_cluster_models && !overview.status.cluster_enabled}
                          Takes effect while Cluster is on.
                        {/if}
                      </div>
                    </div>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={Boolean(overview.status.public_donate_cluster_models)}
                      aria-labelledby="cluster-donate-label"
                      aria-describedby="cluster-donate-help"
                      disabled={busy}
                      onclick={() =>
                        handleTogglePolicy(
                          { public_donate_cluster_models: !overview?.status.public_donate_cluster_models },
                          overview?.status.public_donate_cluster_models
                            ? "Pooled cluster models no longer shared to the Public Pool"
                            : "Pooled cluster models shared to the Public Pool through this coordinator"
                        )}
                    >
                      {overview.status.public_donate_cluster_models ? "On" : "Off"}
                    </button>
                  </div>

                  <div class="divider"></div>

                  <div class="toggle-row" class:disabled-row={!bridgedDonationSupported}>
                    <div>
                      <div class="row-label" id="bridged-donate-label">Share Bridged Studio Capabilities to Public Pool</div>
                      <div class="row-help" id="bridged-donate-help">
                        {#if !bridgedDonationSupported}
                          Needs a newer LUCID service.
                        {/if}
                        Let capabilities from Bridged Local Studios reach the Public Pool when the studio marks the model's licence as shareable. A studio can't publish anything on its own: this switch is your approval. Off by default.
                      </div>
                    </div>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={Boolean(overview.status.public_donate_bridged_capabilities)}
                      aria-labelledby="bridged-donate-label"
                      aria-describedby="bridged-donate-help"
                      disabled={busy || !bridgedDonationSupported}
                      onclick={() =>
                        handleTogglePolicy(
                          { public_donate_bridged_capabilities: !overview?.status.public_donate_bridged_capabilities },
                          overview?.status.public_donate_bridged_capabilities
                            ? "Bridged studio capabilities no longer shared to the Public Pool"
                            : "Shareable bridged studio capabilities offered to the Public Pool"
                        )}
                    >
                      {overview.status.public_donate_bridged_capabilities ? "On" : "Off"}
                    </button>
                  </div>
                </div>
              {/if}
            {/if}
          {:else if settingsTab === "resources"}
            {#if modelStorageError}
              <div class="modal-error" role="alert">{modelStorageError}</div>
            {/if}
            {#if overview.probe}
              <OnboardingSheet
                hardware={overview.probe.hardware}
                status={overview.status}
                {busy}
                adjustMode
                embedded
                storageDir={overview.status.model_storage_dir ?? null}
                storageIsCustom={Boolean(overview.status.model_storage_is_custom)}
                storageBusy={changingModelStorage}
                onChooseStorageDir={handleChooseModelStorageDir}
                onResetStorageDir={handleResetModelStorageDir}
                onAutoSave={handleAutoSaveResourceBudgets}
                onComplete={handleCompleteOnboarding}
              />
            {:else}
              <div class="card compact">
                <div class="row-label">Hardware details loading…</div>
                <div class="row-help">Wait a moment for the device probe to complete.</div>
              </div>
            {/if}
          {:else if settingsTab === "chat"}
            {#if !clientOnlyMode}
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
            {/if}

            <div class="field">
              <label for="reply-length">Reply Length Limit</label>
              <select
                id="reply-length"
                value={pendingOutputTokens ?? overview.status.chat_max_output_tokens ?? 4096}
                disabled={pendingOutputTokens !== null || pendingContextSize !== null}
                aria-describedby="reply-length-help"
                onchange={(event) => handleOutputTokensChange(Number(event.currentTarget.value))}
              >
                <option value={1024}>1K tokens</option>
                <option value={2048}>2K tokens</option>
                <option value={4096}>4K tokens (Default)</option>
                <option value={8192}>8K tokens</option>
                <option value={16384} disabled={overview.status.llama_ctx_size < 32768}>
                  16K tokens{overview.status.llama_ctx_size < 32768 ? " (needs a 32K Context Window)" : ""}
                </option>
              </select>
              <div class="row-help" id="reply-length-help">
                Longest reply Desktop Chat asks for. Room for it stays free in the context window, up to a quarter of the window, and a request never asks for more than the window has left. A reply that reaches the limit offers Continue. Replies served by network peers stay capped at 8K.
              </div>
              {#if outputTokensError}<div class="row-help" role="alert">{outputTokensError}</div>{/if}
            </div>

            <div class="field kv-cache-field">
              <label class="kv-toggle-label" for="chat-auto-compact">
                <input
                  id="chat-auto-compact"
                  type="checkbox"
                  checked={pendingAutoCompact ?? overview.status.chat_auto_compact ?? true}
                  disabled={pendingAutoCompact !== null}
                  aria-describedby="chat-auto-compact-help"
                  onchange={(event) => handleAutoCompactChange(event.currentTarget.checked)}
                />
                <span>Auto-compact long chats</span>
              </label>
              <div class="row-help" id="chat-auto-compact-help">
                When the next request would crowd out room for the reply (at 75 to 85% of the context window), the active model summarizes earlier turns; your full scrollback stays visible. When off, the oldest turns are left out of the request instead.
              </div>
              {#if autoCompactError}<div class="row-help" role="alert">{autoCompactError}</div>{/if}
            </div>

            {#if !clientOnlyMode}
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

              <div class="field kv-cache-field">
                <label class="kv-toggle-label" for="auto-discover-local-models">
                  <input
                    id="auto-discover-local-models"
                    type="checkbox"
                    checked={pendingAutoDiscover ?? autoDiscoverEnabled}
                    disabled={pendingAutoDiscover !== null || discoveringModels}
                    aria-describedby="auto-discover-local-models-help"
                    onchange={(event) => void handleAutoDiscoverToggle(event.currentTarget.checked)}
                  />
                  <span>Auto-discover local inference engines &amp; models</span>
                </label>
                <div class="row-help" id="auto-discover-local-models-help">
                  Read-only scan of LM Studio custom folders, HuggingFace Hub cache, llama.cpp cache, Jan, GPT4All, and top-level Downloads for compatible GGUF models. Discovered models are never shared until you explicitly click Provide.
                </div>
                {#if detectedEnginesSummary}
                  <div class="row-help">Detected: {detectedEnginesSummary}</div>
                {/if}
                {#if autoDiscoverError}<div class="row-help" role="alert">{autoDiscoverError}</div>{/if}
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
            {/if}
          {:else if settingsTab === "images"}
            {#if overview.status.tor_socks5_active}
              <div class="card compact">
                <div class="row-label">Image generation unavailable in Tor mode</div>
                <div class="row-help">
                  LUMEN runtime downloads and image generation are disabled while Tor / TailsOS mode is active.
                </div>
              </div>
            {:else}
              {#if lumenError}
                <div class="modal-error" role="alert">{lumenError}</div>
              {/if}
              <LumenControls
                status={lumenStatus}
                onStatus={handleLumenStatusUpdate}
                disabled={lumenLoading}
                chatImageToolEnabled={lumenToolsEnabled}
                onToggleChatImageTool={(enabled) => void handleChatImageToolChange(enabled)}
                onManageModels={() => {
                  showSettingsModal = false;
                  handleOpenModels("images");
                }}
              />
            {/if}
          {:else}
            <div class="settings-about-hero">
              <div class="about-logo-tile" aria-hidden="true">
                <img src={lucidLogo} alt="" width="48" height="48" />
              </div>
              <div class="settings-about-title">
                <h4>LUCID</h4>
                <p class="about-version">
                  Version {formatVersionLabel(updateCheck?.current_version ?? "0.2.0")} · Private Peer-to-Peer AI
                </p>
              </div>
            </div>

            <div class="card compact">
              <div class="toggle-row">
                <div>
                  <div class="row-label">GitHub Repository</div>
                  <div class="row-help mono">github.com/msitarzewski/phase</div>
                </div>
                <button
                  type="button"
                  onclick={() =>
                    handleOpenAboutLink("github", "https://github.com/msitarzewski/phase", "GitHub URL")}
                >
                  {overview.status.tor_socks5_active ? "Copy Link" : "Open"}
                </button>
              </div>

              <div class="divider"></div>

              <div class="toggle-row">
                <div>
                  <div class="row-label">Donate &amp; Sponsor</div>
                  <div class="row-help">Support open-source LUCID development on GitHub Sponsors</div>
                </div>
                <button
                  type="button"
                  class="primary"
                  onclick={() =>
                    handleOpenAboutLink(
                      "donate",
                      "https://github.com/sponsors/msitarzewski",
                      "Donate URL"
                    )}
                >
                  {overview.status.tor_socks5_active ? "Copy Link" : "Sponsor"}
                </button>
              </div>

              <div class="divider"></div>

              <div class="toggle-row">
                <div>
                  <div class="row-label">More Tools by Michael</div>
                  <div class="row-help mono">msitarzewski.com</div>
                </div>
                <button
                  type="button"
                  onclick={() =>
                    handleOpenAboutLink("website", "https://msitarzewski.com", "Website URL")}
                >
                  {overview.status.tor_socks5_active ? "Copy Link" : "Open"}
                </button>
              </div>
            </div>

            <div class="card compact about-card">
              <h3>About Phase &amp; LUCID</h3>
              <p>
                LUCID pools idle GPUs and unified memory across your own devices and Trusted Circles
                to run open-weight AI models privately—with end-to-end encryption, signed execution
                receipts, and zero central servers or telemetry.
              </p>
              <div class="about-links">
                <button
                  type="button"
                  class="ghost"
                  onclick={() => {
                    showSettingsModal = false;
                    handleOpenTour();
                  }}
                >
                  Take a Guided Tour
                </button>
              </div>
            </div>
          {/if}
        </div>

        <div class="settings-footer">
          <button class="primary" onclick={() => (showSettingsModal = false)}>Done</button>
        </div>
      </div>
    </div>
  </div>
{/if}

{#if showBootUsbModal}
  <CreateBootUsbModal onClose={() => (showBootUsbModal = false)} />
{/if}

<!-- About LUCID Modal -->
{#if showAboutModal}
  <div class="backdrop">
    <div class="modal about-modal" role="dialog" aria-modal="true" aria-labelledby="about-title">
      <div class="modal-head">
        <span class="about-kicker">About</span>
        {@render modalCloseBtn(() => (showAboutModal = false))}
      </div>

      <div class="about-hero">
        <div class="about-logo-tile" aria-hidden="true">
          <img src={lucidLogo} alt="" width="48" height="48" />
        </div>
        <h2 id="about-title">LUCID</h2>
        <p class="about-version">
          Private peer-to-peer AI · {updateCheck?.current_version ?? "v0.2.0"}
        </p>
      </div>

      <div class="about-sections">
        <section class="card compact about-card">
          <h3>The Goal</h3>
          <p>
            LUCID lets people pool idle GPUs and unified memory across their own devices and Trusted
            Circles to run open-weight AI models privately—with end-to-end encryption, signed
            execution receipts, and zero central servers or telemetry.
          </p>
        </section>

        <section class="card compact about-card">
          <h3>Why Do It</h3>
          <p>
            Today’s best AI models either lock your prompts inside cloud APIs or demand datacenter
            hardware no single laptop owns. By combining the Macs, Linux rigs, and Windows PCs you
            and the people you trust already have, everyone gets fast, private, verifiable AI they
            actually control.
          </p>
        </section>

        <section class="card compact about-card">
          <h3>How You Can Help</h3>
          <ul class="about-help-list">
            <li>
              <strong>Share idle compute:</strong> Keep LUCID running on plugged-in devices to lend
              unused GPU memory to your circle.
            </li>
            <li>
              <strong>Grow a Trusted Circle:</strong> Share an invite with friends or teammates so
              you can split larger models across multiple GPUs together.
            </li>
            <li>
              <strong>Build &amp; test:</strong> Report issues, share feedback, or contribute code
              and docs to the open-source Phase / LUCID project.
            </li>
          </ul>
          <div class="about-links">
            <button
              type="button"
              class="ghost small"
              onclick={() =>
                handleOpenAboutLink("github", "https://github.com/msitarzewski/phase", "GitHub URL")}
            >
              GitHub Repository
            </button>
            <button
              type="button"
              class="ghost small"
              onclick={() =>
                handleOpenAboutLink(
                  "donate",
                  "https://github.com/sponsors/msitarzewski",
                  "Donate URL"
                )}
            >
              Sponsor
            </button>
            <button
              type="button"
              class="ghost small"
              onclick={() =>
                handleOpenAboutLink("website", "https://msitarzewski.com", "Website URL")}
            >
              msitarzewski.com
            </button>
          </div>
        </section>
      </div>

      <div class="modal-actions">
        <button
          type="button"
          class="ghost"
          onclick={() => {
            showAboutModal = false;
            handleOpenTour();
          }}
        >
          Take a Tour
        </button>
        <button class="primary" onclick={() => (showAboutModal = false)}>Close</button>
      </div>
    </div>
  </div>
{/if}

<!-- Interactive Guided Tour Modal -->
{#if showTourModal}
  {@const step = TOUR_STEPS[tourStep] ?? TOUR_STEPS[0]!}
  <div class="backdrop">
    <div class="modal tour-modal" role="dialog" aria-modal="true" aria-labelledby="tour-title">
      <div class="modal-head">
        <span class="about-kicker">{step.kicker}</span>
        {@render modalCloseBtn(() => (showTourModal = false))}
      </div>

      <div class="tour-hero">
        {#if tourStep === 0}
          <div class="about-logo-tile" aria-hidden="true">
            <img src={lucidLogo} alt="" width="48" height="48" />
          </div>
        {/if}
        <h2 id="tour-title">{step.title}</h2>
        <p class="tour-body">{step.body}</p>
      </div>

      <div class="card compact tour-points">
        <ul>
          {#each step.bullets as bullet}
            <li>{bullet}</li>
          {/each}
        </ul>
      </div>

      <div class="tour-footer">
        <div class="tour-dots" role="tablist" aria-label="Tour steps">
          {#each TOUR_STEPS as _, idx (idx)}
            <button
              type="button"
              role="tab"
              class="tour-dot"
              class:active={tourStep === idx}
              aria-label={`Step ${idx + 1}`}
              aria-selected={tourStep === idx}
              onclick={() => (tourStep = idx)}
            ></button>
          {/each}
        </div>

        <div class="tour-nav">
          {#if step.action && step.actionLabel}
            <button
              type="button"
              class="ghost"
              onclick={() => {
                const act = step.action;
                showTourModal = false;
                if (act === "models" && !consumerView) showModelsModal = true;
                else if (act === "cluster" && !clientOnlyMode && !consumerView) void handleOpenCluster();
                else if (act === "monitor") void handleOpenMonitor();
              }}
            >
              {step.actionLabel}
            </button>
          {/if}
          {#if tourStep > 0}
            <button type="button" onclick={() => (tourStep -= 1)}>Back</button>
          {/if}
          {#if tourStep < TOUR_STEPS.length - 1}
            <button type="button" class="primary" onclick={() => (tourStep += 1)}>Next</button>
          {:else}
            <button type="button" class="primary" onclick={() => (showTourModal = false)}>
              Get Started
            </button>
          {/if}
        </div>
      </div>
    </div>
  </div>
{/if}

<style>
  .shell {
    position: relative;
    display: flex;
    flex-direction: column;
    height: 100%;
  }

  .app-footer {
    position: absolute;
    left: 0;
    right: 0;
    bottom: 0;
    z-index: 20;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    height: 30px;
    padding: 0 12px;
    border-top: 1px solid color-mix(in srgb, var(--border) 45%, transparent);
    background: color-mix(in srgb, var(--bg) 42%, transparent);
    backdrop-filter: blur(20px) saturate(180%);
    -webkit-backdrop-filter: blur(20px) saturate(180%);
    font-size: 11.5px;
    color: var(--text-secondary);
  }

  .footer-left,
  .footer-right {
    display: flex;
    align-items: center;
    gap: 8px;
    min-width: 0;
  }

  .footer-status-btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 2px 8px 2px 6px;
    border-radius: 6px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-secondary);
    font-size: 11.5px;
    font-weight: 560;
    line-height: 1.2;
  }

  .footer-status-btn:hover:not(:disabled) {
    background: var(--bg-subtle);
    color: var(--text);
  }

  .footer-status-btn .dot {
    width: 7px;
    height: 7px;
  }

  .footer-tor-chip {
    padding: 1px 7px;
    border-radius: 999px;
    font-size: 10.5px;
    font-weight: 600;
    color: #e9d5ff;
    background: rgba(147, 51, 234, 0.24);
    border: 1px solid rgba(192, 132, 252, 0.42);
  }

  .footer-serving-chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 1px 8px;
    border-radius: 999px;
    font-size: 10.5px;
    font-weight: 600;
    color: var(--text-secondary);
    background: var(--bg-subtle);
    border: 1px solid var(--border);
    white-space: nowrap;
  }

  .footer-serving-chip:hover {
    color: var(--text-primary);
    border-color: var(--border-strong, var(--border));
  }

  .footer-serving-chip.live-public {
    color: #b45309;
    background: rgba(245, 158, 11, 0.14);
    border-color: rgba(245, 158, 11, 0.4);
  }

  .footer-serving-chip.live-circle {
    color: #1d4ed8;
    background: rgba(59, 130, 246, 0.14);
    border-color: rgba(59, 130, 246, 0.4);
  }

  :global([data-theme="dark"]) .footer-serving-chip.live-public {
    color: #fbbf24;
  }

  :global([data-theme="dark"]) .footer-serving-chip.live-circle {
    color: #60a5fa;
  }

  .serving-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: #f59e0b;
    flex: 0 0 auto;
  }

  .footer-serving-chip.live-circle .serving-dot {
    background: #3b82f6;
  }

  .serving-dot.pulsing {
    animation: pool-pulse 1.3s ease-in-out infinite;
  }

  .footer-meta {
    font-size: 11.5px;
    color: var(--text-secondary);
    white-space: nowrap;
  }

  .footer-link-btn {
    border: 0;
    background: transparent;
    padding: 2px 6px;
    border-radius: 6px;
    font-size: 11.5px;
    font-weight: 600;
  }

  .footer-link-btn.accent {
    color: var(--accent);
  }

  .footer-link-btn:hover {
    background: var(--bg-subtle);
  }

  .welcome-stage {
    display: flex;
    flex-direction: column;
    flex: 1;
    min-width: 0;
    min-height: 0;
    height: 100%;
  }

  .welcome-topbar {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    padding: 10px 14px 0;
    flex-shrink: 0;
  }

  .welcome-hero-card {
    align-items: center;
    text-align: center;
  }

  .welcome-logo-tile {
    width: 60px;
    height: 60px;
    border-radius: 15px;
    background: #ffffff;
    border: 1px solid rgba(0, 0, 0, 0.08);
    box-shadow: 0 6px 20px rgba(0, 0, 0, 0.12);
    padding: 6px;
    display: flex;
    align-items: center;
    justify-content: center;
    margin-bottom: 4px;
  }

  .welcome-logo-tile img {
    width: 100%;
    height: 100%;
    object-fit: contain;
    display: block;
  }

  .boot-progress-card {
    max-width: 460px;
    gap: 10px;
  }

  .boot-sequence {
    width: 100%;
    display: flex;
    flex-direction: column;
    gap: 8px;
    margin-top: 6px;
  }

  .boot-status-line {
    font-size: 11.5px;
    line-height: 1.45;
    color: var(--text-secondary);
    text-align: center;
  }

  .boot-status-prefix {
    color: var(--text);
    font-weight: 600;
    margin-right: 4px;
  }

  .boot-stepper {
    display: flex;
    align-items: center;
    justify-content: center;
    gap: 7px;
    margin-top: 2px;
    flex-wrap: wrap;
  }

  .boot-step {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font-size: 11px;
    color: var(--text-secondary);
    opacity: 0.45;
    transition: opacity 0.2s ease, color 0.2s ease;
  }

  .boot-step.active {
    opacity: 1;
    color: var(--text);
    font-weight: 600;
  }

  .boot-step.done {
    opacity: 0.85;
    color: var(--text-secondary);
  }

  .boot-step-dot {
    width: 6px;
    height: 6px;
    border-radius: 999px;
    background: var(--border);
  }

  .boot-step.active .boot-step-dot {
    background: var(--accent);
  }

  .boot-step.done .boot-step-dot {
    background: var(--green);
  }

  .boot-step-sep {
    font-size: 11px;
    color: var(--text-secondary);
    opacity: 0.35;
  }

  .boot-progress-track {
    width: 100%;
    height: 6px;
    border-radius: 999px;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
    overflow: hidden;
    position: relative;
  }

  .boot-progress-fill {
    height: 100%;
    border-radius: 999px;
    background: linear-gradient(
      90deg,
      var(--accent) 0%,
      color-mix(in srgb, var(--accent) 65%, #ffffff) 50%,
      var(--accent) 100%
    );
    background-size: 200% 100%;
    transition: width 0.35s ease;
    animation: boot-shimmer 1.6s linear infinite;
  }

  @keyframes boot-shimmer {
    from {
      background-position: 200% 0;
    }
    to {
      background-position: -200% 0;
    }
  }

  .modal.models-modal {
    width: calc(100vw - 36px);
    max-width: 1280px;
    height: calc(100vh - 48px);
    max-height: calc(100vh - 48px);
    padding: 0;
    gap: 0;
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }

  .modal-head.models-modal-head {
    margin: 0;
    padding: 13px 16px 13px 20px;
    align-items: center;
    gap: 16px;
    border-bottom: 1px solid var(--border);
    flex-shrink: 0;
  }

  .models-modal-head-left {
    display: flex;
    align-items: center;
    gap: 14px;
    min-width: 0;
  }

  .modal-head.models-modal-head h2 {
    margin: 0;
    font-size: 16px;
    line-height: 1.2;
  }

  .models-mode-tabs {
    display: inline-flex;
    align-items: center;
    gap: 2px;
    padding: 3px;
    border-radius: 9px;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
  }

  .models-mode-tab {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 4px 11px;
    border: none;
    border-radius: 6px;
    background: transparent;
    color: var(--text-secondary);
    font-size: 12.5px;
    font-weight: 500;
    line-height: 1.3;
    white-space: nowrap;
  }

  .models-mode-tab:hover {
    color: var(--text);
    background: var(--bg-hover);
  }

  .models-mode-tab.active {
    background: var(--bg-elevated);
    color: var(--text);
    font-weight: 600;
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.12);
  }

  .models-mode-count {
    font-size: 11px;
    font-weight: 600;
    padding: 0 6px;
    border-radius: 999px;
    background: var(--bg-subtle);
    color: var(--text-secondary);
    font-variant-numeric: tabular-nums;
  }

  .models-modal-head-actions {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-shrink: 0;
  }

  .models-reload-btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 30px;
    padding: 0 11px;
    border-radius: 8px;
    font-size: 12.5px;
    font-weight: 500;
    white-space: nowrap;
  }

  .models-discover-btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    height: 30px;
    padding: 0 11px;
    border-radius: 8px;
    font-size: 12.5px;
    font-weight: 500;
    white-space: nowrap;
    border-color: rgba(16, 185, 129, 0.42);
    color: var(--accent, #10b981);
  }

  .models-discover-btn:hover:not(:disabled) {
    background: rgba(16, 185, 129, 0.12);
  }

  .detected-engines-strip {
    margin-top: 8px;
    padding: 6px 8px;
    border-radius: 7px;
    background: var(--surface-subtle, rgba(255, 255, 255, 0.04));
    border: 1px solid var(--border, rgba(255, 255, 255, 0.08));
    font-size: 11.5px;
    line-height: 1.35;
    color: var(--text-muted, #9aa0a6);
    display: flex;
    flex-wrap: wrap;
    gap: 4px;
  }

  .detected-engines-label {
    font-weight: 600;
    color: var(--text, inherit);
  }

  .detected-engines-list {
    word-break: break-word;
  }

  .empty-discover-btn {
    margin-top: 10px;
  }

  .images-models-view {
    flex: 1;
    min-height: 0;
    overflow-y: auto;
    padding: 20px 24px 24px;
    display: flex;
    flex-direction: column;
    gap: 20px;
    max-width: 860px;
    width: 100%;
    margin: 0 auto;
  }

  .images-runtime-banner {
    border-color: rgba(217, 119, 6, 0.35);
    background: rgba(217, 119, 6, 0.08);
  }

  .images-section {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .images-section-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 0 2px;
  }

  .images-section-head h3 {
    margin: 0;
    font-size: 12px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-secondary);
  }

  .images-list-card {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .image-catalog-row {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .image-dl-progress {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .image-dl-track {
    height: 6px;
    border-radius: 999px;
    background: var(--bg-subtle);
    overflow: hidden;
  }

  .image-dl-fill {
    height: 100%;
    border-radius: 999px;
    background: var(--accent);
    transition: width 180ms ease;
  }

  .image-dl-meta {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    font-size: 11.5px;
    color: var(--text-secondary);
    flex-wrap: wrap;
  }

  .images-local-import {
    background: var(--bg-subtle);
  }

  .local-import-select {
    flex-shrink: 0;
    padding: 6px 10px;
    border: 1px solid var(--border);
    border-radius: 8px;
    background: var(--bg-elevated);
    color: var(--text);
    font: inherit;
    font-size: 12.5px;
    outline: none;
  }

  .divider.compact {
    margin: 10px 0;
  }

  .danger-link {
    color: var(--red);
  }

  /* Starter models: welcome recommendation card + Models → Text strip */
  .starter-hero {
    width: 100%;
    box-sizing: border-box;
    text-align: left;
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 14px 16px;
    border: 1px solid var(--border);
    border-radius: 12px;
    background: var(--bg-subtle);
  }

  .public-pool-connecting {
    width: 100%;
    box-sizing: border-box;
    text-align: left;
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding: 13px 15px;
    border: 1px solid color-mix(in srgb, var(--accent) 38%, var(--border));
    border-radius: 12px;
    background: var(--bg-subtle);
  }

  .public-pool-connecting-head {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 13.5px;
    color: var(--text);
  }

  .pool-pulse-dot {
    width: 8px;
    height: 8px;
    border-radius: 50%;
    background: var(--accent);
    flex-shrink: 0;
    animation: pool-pulse 1.3s ease-in-out infinite;
  }

  .pool-pulse-dot.idle {
    background: var(--amber);
    animation: none;
  }

  @keyframes pool-pulse {
    0%, 100% { opacity: 1; transform: scale(1); }
    50% { opacity: 0.4; transform: scale(0.85); }
  }

  .public-pool-connecting-sub {
    margin: 0;
    font-size: 12.5px;
    line-height: 1.45;
    color: var(--text-secondary);
  }

  .public-pool-connecting-actions {
    display: flex;
    align-items: center;
    gap: 8px;
    margin-top: 2px;
  }

  .starter-hero-eyebrow {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--accent);
  }

  .starter-hero-title {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 8px;
  }

  .starter-hero-title .row-fit {
    margin-top: 0;
  }

  .starter-hero-name {
    font-size: 15px;
    font-weight: 600;
  }

  .starter-hero-meta,
  .starter-tile-meta {
    font-size: 12px;
    color: var(--text-secondary);
  }

  .starter-controls {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .starter-actions {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 8px;
    flex-wrap: wrap;
  }

  .starter-error {
    font-size: 12px;
    color: var(--red);
    overflow-wrap: anywhere;
  }

  .starter-strip {
    flex-shrink: 0;
    padding: 8px 18px 12px;
    background: var(--bg);
    border-bottom: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .starter-strip-head {
    display: flex;
    align-items: center;
    gap: 10px;
    width: 100%;
    padding: 4px 6px;
    text-align: left;
  }

  .starter-strip-title {
    font-size: 12px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-secondary);
    white-space: nowrap;
  }

  .starter-strip-sub {
    flex: 1;
    min-width: 0;
    font-size: 12px;
    font-weight: 400;
    color: var(--text-secondary);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .starter-chevron {
    width: 16px;
    height: 16px;
    flex-shrink: 0;
    color: var(--text-secondary);
    transition: transform 150ms ease;
  }

  .starter-chevron.open {
    transform: rotate(180deg);
  }

  .starter-grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(210px, 1fr));
    gap: 10px;
    max-height: 300px;
    overflow-y: auto;
  }

  .starter-tile {
    display: flex;
    flex-direction: column;
    gap: 6px;
    padding: 10px 12px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: 12px;
    box-shadow: var(--shadow);
  }

  .starter-tile.recommended {
    border-color: var(--accent);
  }

  .starter-tile-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }

  .starter-tile-name {
    font-size: 13px;
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .starter-reco {
    font-size: 10.5px;
    font-weight: 600;
    color: var(--accent);
    white-space: nowrap;
  }

  .starter-tile .starter-controls {
    margin-top: auto;
  }

  .images-footer {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding-top: 4px;
    flex-wrap: wrap;
  }

  .reload-ico {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
  }

  .reload-ico.spinning {
    animation: modelsSpin 0.85s linear infinite;
  }

  @keyframes modelsSpin {
    from {
      transform: rotate(0deg);
    }
    to {
      transform: rotate(360deg);
    }
  }

  .models-modal-body {
    flex: 1;
    min-height: 0;
    display: flex;
    flex-direction: column;
    overflow: hidden;
  }

  .settings-inline-actions {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
  }

  .danger-text {
    color: var(--red);
  }

  .modal.tour-modal {
    width: min(540px, 92vw);
    max-width: 540px;
    max-height: calc(100vh - 40px);
    overflow-y: auto;
  }

  .tour-hero {
    display: flex;
    flex-direction: column;
    align-items: flex-start;
    gap: 8px;
    margin: 4px 0 12px;
  }

  .tour-hero h2 {
    margin: 2px 0 0;
    font-size: 20px;
    letter-spacing: -0.02em;
  }

  .tour-body {
    margin: 0;
    font-size: 13.5px;
    line-height: 1.55;
    color: var(--text-secondary);
  }

  .tour-points ul {
    margin: 0;
    padding-left: 18px;
    display: flex;
    flex-direction: column;
    gap: 6px;
    font-size: 12.8px;
    line-height: 1.48;
    color: var(--text);
  }

  .tour-footer {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    margin-top: 16px;
    flex-wrap: wrap;
  }

  .tour-dots {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .tour-dot {
    width: 7px;
    height: 7px;
    padding: 0;
    border-radius: 999px;
    border: 0;
    background: var(--border);
    transition: width 140ms ease, background 140ms ease;
  }

  .tour-dot.active {
    width: 18px;
    background: var(--accent);
  }

  .tour-nav {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .app-menu-wrap {
    position: relative;
  }

  .app-menu-trigger {
    position: relative;
    width: 32px;
    height: 32px;
    padding: 0;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: 9px;
  }

  .app-menu-trigger.open {
    background: var(--bg-subtle);
    border-color: var(--border);
  }

  .app-menu-trigger .ui-icon {
    width: 16px;
    height: 16px;
    transition: transform 140ms ease;
  }

  .app-menu-trigger.open .ui-icon {
    transform: rotate(180deg);
  }

  .menu-badge-dot {
    position: absolute;
    top: 5px;
    right: 5px;
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--accent);
  }

  .app-menu-popover {
    position: absolute;
    top: calc(100% + 6px);
    right: 0;
    min-width: 190px;
    padding: 5px;
    border-radius: 12px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    box-shadow: 0 12px 32px rgba(0, 0, 0, 0.16), 0 2px 6px rgba(0, 0, 0, 0.08);
    z-index: 90;
    display: flex;
    flex-direction: column;
    gap: 1px;
  }

  .app-menu-item {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 14px;
    width: 100%;
    padding: 7px 10px;
    border: 0;
    border-radius: 8px;
    background: transparent;
    color: var(--text);
    font-size: 13px;
    font-weight: 500;
    text-align: left;
  }

  .app-menu-item:hover:not(:disabled) {
    background: var(--bg-subtle);
  }

  .menu-meta {
    font-size: 11.5px;
    color: var(--text-secondary);
    font-weight: 500;
  }

  .menu-meta.accent {
    color: var(--accent);
    font-weight: 600;
  }

  .app-menu-sep {
    height: 1px;
    margin: 4px 6px;
    background: var(--border);
  }

  .conn-modal-title-wrap {
    display: flex;
    align-items: center;
    gap: 9px;
  }

  .conn-summary-card {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .conn-summary-grid {
    display: grid;
    grid-template-columns: repeat(2, minmax(0, 1fr));
    gap: 10px 14px;
  }

  .conn-stat {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
  }

  .conn-stat-label {
    font-size: 11px;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-secondary);
    font-weight: 600;
  }

  .conn-stat-value {
    font-size: 13px;
    font-weight: 600;
    color: var(--text);
  }

  .conn-meta-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    padding-top: 8px;
    border-top: 1px solid var(--border);
    font-size: 12px;
    color: var(--text-secondary);
    flex-wrap: wrap;
  }

  .modal.about-modal {
    width: min(520px, 92vw);
    max-width: 520px;
  }

  .about-kicker {
    font-size: 12px;
    font-weight: 600;
    line-height: 24px;
    text-transform: uppercase;
    letter-spacing: 0.06em;
    color: var(--text-secondary);
  }

  .about-hero {
    display: flex;
    flex-direction: column;
    align-items: center;
    text-align: center;
    gap: 8px;
    margin: 2px 0 14px;
  }

  .about-logo-tile {
    width: 60px;
    height: 60px;
    border-radius: 15px;
    background: #ffffff;
    border: 1px solid rgba(0, 0, 0, 0.08);
    box-shadow: 0 6px 20px rgba(0, 0, 0, 0.12);
    padding: 6px;
    display: flex;
    align-items: center;
    justify-content: center;
  }

  .about-logo-tile img {
    width: 100%;
    height: 100%;
    object-fit: contain;
    display: block;
  }

  .about-hero h2 {
    margin: 2px 0 0;
    font-size: 20px;
    letter-spacing: 0.05em;
  }

  .about-version {
    margin: 0;
    font-size: 12.5px;
    color: var(--text-secondary);
  }

  .about-sections {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .about-card h3 {
    margin: 0 0 5px;
    font-size: 13px;
    font-weight: 650;
    color: var(--text);
  }

  .about-card p {
    margin: 0;
    font-size: 12.8px;
    line-height: 1.52;
    color: var(--text-secondary);
  }

  .about-help-list {
    margin: 0;
    padding-left: 18px;
    display: flex;
    flex-direction: column;
    gap: 5px;
    font-size: 12.6px;
    line-height: 1.48;
    color: var(--text-secondary);
  }

  .about-help-list strong {
    color: var(--text);
  }

  .about-links {
    display: flex;
    flex-wrap: wrap;
    gap: 8px;
    margin-top: 10px;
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
    flex-shrink: 0;
  }

  .actions button {
    white-space: nowrap;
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

  .modal-error {
    margin-top: 10px;
    padding: 9px 12px;
    border-radius: 8px;
    font-size: 13px;
    line-height: 1.4;
    background: rgba(220, 38, 38, 0.12);
    color: var(--red);
    border: 1px solid rgba(220, 38, 38, 0.28);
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
    grid-template-columns: clamp(230px, 28%, 310px) minmax(0, 1fr);
    flex: 1;
    min-height: 0;
  }

  @media (max-width: 780px) {
    .workspace {
      grid-template-columns: 1fr;
      grid-template-rows: minmax(170px, 38%) minmax(0, 1fr);
    }

    .sidebar {
      border-right: none;
      border-bottom: 1px solid var(--border);
    }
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
    display: flex;
    align-items: center;
    background: var(--bg-subtle);
    padding: 3px;
    border-radius: var(--radius-sm);
    gap: 2px;
  }

  .segmented button {
    flex: 1 1 auto;
    border: none;
    background: transparent;
    padding: 5px 6px;
    font-size: 11.5px;
    border-radius: 7px;
    white-space: nowrap;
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

  .ephemeral-chip {
    margin-left: 6px;
    vertical-align: 1px;
    font-weight: 560;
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
    padding: clamp(16px, 2.5vw, 28px) clamp(18px, 3vw, 34px);
    min-width: 0;
  }

  .detail-inner {
    width: 100%;
    max-width: 760px;
    display: flex;
    flex-direction: column;
    gap: 18px;
  }

  .detail-inner h1 {
    overflow-wrap: anywhere;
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

  .toggle-row.disabled-row .row-label {
    color: var(--text-secondary);
  }

  .studio-pills {
    list-style: none;
    margin: 4px 0 0;
    padding: 0;
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
  }

  .studio-pill {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 3px 10px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--bg-subtle);
    font-size: 12px;
  }

  .studio-dot {
    width: 6px;
    height: 6px;
    border-radius: 999px;
    background: var(--green);
  }

  .studio-name {
    font-weight: 600;
    color: var(--text);
  }

  .studio-count {
    color: var(--text-secondary);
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
    white-space: nowrap;
    flex-shrink: 0;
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
    max-height: calc(100vh - 40px);
    overflow-y: auto;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: 16px;
    padding: 0 24px;
    box-shadow: 0 18px 48px rgba(0, 0, 0, 0.25);
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  .modal.wide {
    max-width: 560px;
  }

  .modal-head {
    position: sticky;
    top: 0;
    z-index: 3;
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 16px;
    margin: 0 -24px;
    padding: 20px 20px 16px 24px;
    background: var(--bg-elevated);
    border-bottom: 1px solid var(--border);
  }

  .modal-head h2 {
    margin: 0;
    font-size: 18px;
    line-height: 1.3;
  }

  .modal-close-btn {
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

  .modal-close-btn:hover:not(:disabled) {
    color: var(--text);
    background: var(--bg-subtle);
  }

  .modal-close-btn svg {
    width: 15px;
    height: 15px;
    display: block;
  }

  .cluster-modal,
  .peers-modal,
  .about-modal {
    max-height: calc(100vh - 40px);
    overflow-y: auto;
  }

  .settings-modal {
    width: min(760px, 94vw);
    max-width: 760px;
    height: min(640px, calc(100vh - 48px));
    max-height: calc(100vh - 40px);
    display: flex;
    flex-direction: row;
    overflow: hidden;
    padding: 0;
    gap: 0;
  }

  .settings-sidebar {
    width: 204px;
    flex-shrink: 0;
    background: var(--bg-sidebar);
    border-right: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    padding: 16px 10px 14px;
    gap: 10px;
  }

  .settings-sidebar-head {
    padding: 2px 10px 4px;
  }

  .settings-sidebar-head h2 {
    margin: 0;
    font-size: 16px;
    font-weight: 650;
    letter-spacing: -0.015em;
    color: var(--text);
  }

  .settings-nav {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .settings-nav-item {
    width: 100%;
    height: 34px;
    padding: 0 10px;
    border: none;
    border-radius: 8px;
    background: transparent;
    color: var(--text);
    font-size: 13px;
    font-weight: 500;
    display: flex;
    align-items: center;
    gap: 9px;
    text-align: left;
    transition: background 0.12s ease, color 0.12s ease;
  }

  .settings-nav-item:hover:not(.active) {
    background: var(--bg-hover);
  }

  .settings-nav-item.active {
    background: var(--accent);
    color: #ffffff;
  }

  .settings-nav-icon {
    width: 22px;
    height: 22px;
    border-radius: 6px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
    color: #ffffff;
  }

  .settings-nav-icon svg {
    width: 13px;
    height: 13px;
    display: block;
  }

  .settings-nav-icon.general {
    background: #8e8e93;
  }

  .settings-nav-icon.resources {
    background: #34c759;
  }

  .settings-nav-icon.chat {
    background: #007aff;
  }

  .settings-nav-icon.images {
    background: #af52de;
  }

  .settings-nav-icon.about {
    background: #5856d6;
  }

  .settings-nav-icon.sharing {
    background: #ff9500;
  }

  .settings-device-name-field {
    display: inline-flex;
    align-items: center;
    gap: 8px;
    flex-shrink: 0;
  }

  .settings-about-hero {
    display: flex;
    align-items: center;
    gap: 14px;
    padding: 4px 2px 2px;
  }

  .settings-about-title {
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .settings-about-title h4 {
    margin: 0;
    font-size: 18px;
    font-weight: 700;
    letter-spacing: 0.03em;
    color: var(--text);
  }

  .settings-nav-item.active .settings-nav-icon {
    background: rgba(255, 255, 255, 0.22);
    color: #ffffff;
  }

  .settings-nav-label {
    flex: 1;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .settings-nav-dot {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    flex-shrink: 0;
  }

  .settings-nav-dot.ready {
    background: var(--green);
  }

  .settings-nav-item.active .settings-nav-dot.ready {
    background: #ffffff;
  }

  .settings-nav-badge {
    width: 7px;
    height: 7px;
    border-radius: 50%;
    background: var(--accent);
    flex-shrink: 0;
  }

  .settings-nav-item.active .settings-nav-badge {
    background: #ffffff;
  }

  .settings-main {
    flex: 1 1 auto;
    min-width: 0;
    min-height: 0;
    display: flex;
    flex-direction: column;
    background: var(--bg-elevated);
  }

  .settings-pane-header {
    flex-shrink: 0;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
    padding: 15px 18px 14px 22px;
    border-bottom: 1px solid var(--border);
    background: var(--bg-elevated);
  }

  .settings-pane-header h3 {
    margin: 0;
    font-size: 16px;
    font-weight: 650;
    letter-spacing: -0.015em;
    color: var(--text);
  }

  .settings-body {
    flex: 1 1 auto;
    min-height: 0;
    overflow-y: auto;
    -webkit-overflow-scrolling: touch;
    padding: 18px 22px;
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  .settings-footer {
    flex-shrink: 0;
    display: flex;
    justify-content: flex-end;
    gap: 10px;
    padding: 12px 22px 15px;
    background: var(--bg-elevated);
    border-top: 1px solid var(--border);
  }

  @media (max-width: 620px) {
    .settings-modal {
      flex-direction: column;
      height: min(680px, calc(100vh - 36px));
    }

    .settings-sidebar {
      width: 100%;
      border-right: none;
      border-bottom: 1px solid var(--border);
      padding: 12px 14px 10px;
      gap: 8px;
    }

    .settings-sidebar-head {
      padding: 0 2px;
    }

    .settings-nav {
      flex-direction: row;
      gap: 4px;
    }

    .settings-nav-item {
      justify-content: center;
      height: 32px;
      padding: 0 10px;
    }

    .settings-nav-label {
      flex: 0 1 auto;
    }
  }

  .welcome-image-btn {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-size: 12.5px;
    color: var(--text-secondary);
  }

  .welcome-image-btn svg {
    width: 15px;
    height: 15px;
    display: block;
  }

  .welcome-image-btn:hover:not(:disabled) {
    color: var(--text);
  }

  .cluster-modal h3,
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
    position: sticky;
    bottom: 0;
    z-index: 3;
    display: flex;
    justify-content: flex-end;
    gap: 10px;
    margin: auto -24px 0;
    padding: 12px 24px 18px;
    background: var(--bg-elevated);
    border-top: 1px solid var(--border);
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

  .gpu-order-list {
    max-height: 360px;
  }

  .gpu-dragging {
    opacity: 0.45;
  }

  .gpu-grip {
    cursor: grab;
    color: var(--text-secondary);
    user-select: none;
    -webkit-user-select: none;
  }

  .gpu-position {
    min-width: 1.2em;
    text-align: center;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
  }

  .gpu-this-device {
    flex: 1;
    font-weight: 600;
  }

  .gpu-move {
    display: flex;
    flex-direction: column;
  }

  .gpu-move button {
    padding: 1px 6px;
    font-size: 9px;
    line-height: 1.3;
  }

  .gpu-order-announcement {
    position: absolute;
    width: 1px;
    height: 1px;
    margin: 0;
    overflow: hidden;
    clip-path: inset(50%);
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

  /* Live GPU Pool Bar */
  .pool-strip {
    padding: 10px 18px;
    background: var(--bg);
    border-bottom: 1px solid var(--border);
  }

  .pool-card {
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: 12px;
    padding: 10px 14px;
    display: flex;
    flex-direction: column;
    gap: 9px;
    box-shadow: var(--shadow);
  }

  .pool-top {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }

  .pool-summary {
    display: flex;
    align-items: center;
    gap: 9px;
    min-width: 0;
    flex: 1;
  }

  .pool-icon {
    width: 26px;
    height: 26px;
    border-radius: 7px;
    background: var(--bg-subtle);
    color: var(--accent);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }

  .pool-icon svg {
    width: 15px;
    height: 15px;
    display: block;
  }

  .pool-title-group {
    min-width: 0;
    flex: 1;
  }

  .pool-headline {
    display: flex;
    align-items: baseline;
    flex-wrap: wrap;
    gap: 5px;
    font-size: 12.5px;
    line-height: 1.35;
  }

  .pool-label {
    color: var(--text-secondary);
    font-weight: 500;
  }

  .pool-total {
    color: var(--text);
    font-weight: 700;
    font-variant-numeric: tabular-nums;
  }

  .pool-breakdown {
    color: var(--text-secondary);
    font-size: 12px;
    font-variant-numeric: tabular-nums;
  }

  .pool-actions {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
  }

  .pool-path-pill {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    font-size: 11px;
    font-weight: 600;
    padding: 3px 9px;
    border-radius: 999px;
    background: var(--bg-subtle);
    color: var(--text-secondary);
    border: 1px solid var(--border);
    white-space: nowrap;
  }

  .pool-path-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--text-secondary);
    flex-shrink: 0;
  }

  .pool-path-pill.lan,
  .pool-path-pill.direct {
    background: rgba(40, 167, 69, 0.14);
    border-color: rgba(40, 167, 69, 0.3);
    color: var(--green);
  }

  .pool-path-pill.lan .pool-path-dot,
  .pool-path-pill.direct .pool-path-dot {
    background: var(--green);
  }

  .pool-path-pill.relayed,
  .pool-path-pill.paused {
    background: rgba(217, 119, 6, 0.14);
    border-color: rgba(217, 119, 6, 0.34);
    color: var(--amber);
  }

  .pool-path-pill.relayed .pool-path-dot,
  .pool-path-pill.paused .pool-path-dot {
    background: var(--amber);
  }

  .pool-action-btn {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 4px 9px;
    font-size: 11.5px;
    font-weight: 500;
    border-radius: 7px;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
    color: var(--text);
  }

  .pool-action-btn:hover:not(:disabled) {
    background: var(--bg-hover);
  }

  .pool-btn-icon {
    width: 13px;
    height: 13px;
    display: block;
    color: var(--text-secondary);
  }

  .pool-bar {
    display: flex;
    gap: 3px;
    height: 22px;
    width: 100%;
  }

  .pool-seg {
    min-width: 36px;
    border-radius: 6px;
    padding: 0 8px;
    display: flex;
    align-items: center;
    overflow: hidden;
    font-size: 11px;
    font-weight: 600;
    font-variant-numeric: tabular-nums;
    border: 1px solid transparent;
  }

  .pool-seg-text {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .pool-seg.local {
    background: rgba(0, 113, 227, 0.14);
    border-color: rgba(0, 113, 227, 0.32);
    color: var(--accent);
  }

  .pool-seg.helper-a {
    background: rgba(40, 167, 69, 0.14);
    border-color: rgba(40, 167, 69, 0.32);
    color: var(--green);
  }

  .pool-seg.helper-b {
    background: rgba(14, 165, 233, 0.14);
    border-color: rgba(14, 165, 233, 0.34);
    color: var(--pool-b-text);
  }

  .pool-seg.helper-c {
    background: rgba(139, 92, 246, 0.14);
    border-color: rgba(139, 92, 246, 0.34);
    color: var(--pool-c-text);
  }

  .pool-seg.paused {
    background: rgba(217, 119, 6, 0.12);
    border-color: rgba(217, 119, 6, 0.42);
    border-style: dashed;
    color: var(--amber);
    opacity: 0.85;
  }

  .circle-strip-row {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
    padding-top: 2px;
  }

  .circle-strip-label {
    font-size: 11px;
    font-weight: 600;
    color: var(--text-secondary);
    text-transform: uppercase;
    letter-spacing: 0.05em;
    white-space: nowrap;
  }

  .circle-chips {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
    flex: 1;
    min-width: 0;
  }

  .circle-chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 3px 9px;
    border-radius: 999px;
    border: 1px solid var(--border);
    background: var(--bg-subtle);
    color: var(--text);
    font-size: 11.5px;
    font-weight: 500;
    line-height: 1.3;
  }

  button.circle-chip {
    cursor: pointer;
  }

  button.circle-chip:hover {
    background: var(--bg-hover);
  }

  .circle-chip.local {
    border-color: rgba(0, 113, 227, 0.28);
    background: rgba(0, 113, 227, 0.1);
  }

  .circle-chip.offline {
    opacity: 0.7;
  }

  .circle-chip-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--text-secondary);
    flex-shrink: 0;
  }

  .circle-chip-dot.online {
    background: var(--green);
  }

  .circle-chip-meta {
    font-size: 10.5px;
    color: var(--text-secondary);
  }

  .circle-manage-link {
    background: transparent;
    border: none;
    padding: 2px 4px;
    font-size: 11.5px;
    font-weight: 500;
    color: var(--accent);
    cursor: pointer;
    white-space: nowrap;
  }

  .circle-manage-link:hover {
    text-decoration: underline;
  }

  .pill-btn {
    cursor: pointer;
    font: inherit;
    font-size: 12px;
  }

  .pill-btn:hover:not(:disabled) {
    background: var(--bg-hover);
  }

  .consumer-stage {
    flex: 1;
    min-height: 0;
    display: flex;
    background: var(--bg);
  }

  .monitor-panel {
    flex: 0 0 clamp(300px, 30%, 420px);
    min-width: 0;
    /* Ends above the footer, which lies over the bottom of the window. */
    margin-bottom: 30px;
    border-left: 1px solid var(--border);
  }

  /* Leaves the chat more room when both side panels are open in a small window. */
  @media (max-width: 960px) {
    .consumer-stage.with-monitor :global(.history-sidebar) {
      width: 204px;
    }
  }

  .consumer-empty {
    flex: 1;
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 32px 24px;
  }

  .consumer-card {
    width: 100%;
    max-width: 460px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: 14px;
    padding: 26px 24px;
    display: flex;
    flex-direction: column;
    gap: 14px;
    box-shadow: var(--shadow);
  }

  .consumer-card h1 {
    margin: 0;
    font-size: 20px;
    letter-spacing: -0.02em;
  }

  .consumer-card textarea {
    width: 100%;
    box-sizing: border-box;
    resize: vertical;
    padding: 10px 12px;
    border-radius: 9px;
    border: 1px solid var(--border);
    background: var(--bg);
    color: var(--text);
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 12.5px;
  }

  .consumer-actions {
    display: flex;
    align-items: center;
    gap: 10px;
    justify-content: flex-end;
  }

  /* Model Fit Badges */
  .row-fit {
    display: flex;
    align-items: center;
    gap: 5px;
    flex-wrap: wrap;
    margin-top: 2px;
  }

  .fit-chip {
    font-size: 10.5px;
    font-weight: 600;
    padding: 1.5px 7px;
    border-radius: 999px;
    background: var(--bg-subtle);
    color: var(--text-secondary);
    font-variant-numeric: tabular-nums;
  }

  .fit-chip.local {
    background: rgba(40, 167, 69, 0.14);
    color: var(--green);
  }

  .fit-chip.sharded {
    background: rgba(0, 113, 227, 0.14);
    color: var(--accent);
  }

  .fit-chip.needs-memory {
    background: rgba(217, 119, 6, 0.15);
    color: var(--amber);
  }

  .fit-chip.vision,
  .badge.vision {
    background: rgba(124, 58, 237, 0.15);
    color: #8b5cf6;
  }

  .detail-title-row {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 10px;
  }

  .keep-warm-badge {
    margin-left: 6px;
    vertical-align: middle;
  }

  .badge.sharded {
    background: rgba(0, 113, 227, 0.15);
    color: var(--accent);
  }

  .badge.warn {
    background: rgba(217, 119, 6, 0.15);
    color: var(--amber);
  }

  /* Apple HIG Switch */
  .hig-switch {
    width: 40px;
    height: 24px;
    border-radius: 999px;
    border: none;
    background: var(--pop-switch-off, rgba(120, 120, 128, 0.34));
    padding: 2px;
    position: relative;
    cursor: pointer;
    flex-shrink: 0;
    transition: background 150ms ease;
  }

  .hig-switch:hover:not(:disabled) {
    background: var(--pop-switch-off, rgba(120, 120, 128, 0.42));
  }

  .hig-switch.on,
  .hig-switch.on:hover:not(:disabled) {
    background: var(--green);
  }

  .hig-switch-knob {
    display: block;
    width: 20px;
    height: 20px;
    border-radius: 50%;
    background: #ffffff;
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.28);
    transform: translateX(0);
    transition: transform 150ms ease;
  }

  .hig-switch.on .hig-switch-knob {
    transform: translateX(16px);
  }

  /* Peers Modal Cleanup */
  .peer-group {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .peer-group-head {
    display: flex;
    align-items: center;
    gap: 7px;
  }

  .peer-group-head h4 {
    margin: 0;
    font-size: 13px;
  }

  .peer-group-icon {
    width: 16px;
    height: 16px;
    color: var(--green);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    flex-shrink: 0;
  }

  .peer-group-icon svg {
    width: 16px;
    height: 16px;
    display: block;
  }

  .trusted-row {
    border: 1px solid rgba(40, 167, 69, 0.22);
  }

  .peer-identity {
    display: flex;
    flex-direction: column;
    gap: 1px;
    min-width: 0;
  }

  .peer-friendly {
    font-weight: 600;
    color: var(--text);
  }

  .peer-id-sub {
    font-size: 11px;
    color: var(--text-secondary);
  }

  .mesh-disclosure {
    margin-top: 6px;
    border: 1px solid var(--border);
    border-radius: 10px;
    padding: 8px 10px;
    background: var(--bg-subtle);
  }

  .mesh-summary {
    display: flex;
    align-items: center;
    gap: 6px;
    cursor: pointer;
    font-size: 12.5px;
    font-weight: 600;
    color: var(--text-secondary);
    list-style: none;
    user-select: none;
  }

  .mesh-summary::-webkit-details-marker {
    display: none;
  }

  .mesh-chevron {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
    transition: transform 140ms ease;
  }

  .mesh-disclosure[open] .mesh-chevron {
    transform: rotate(90deg);
  }

  .mesh-note {
    margin: 6px 0 8px !important;
    font-size: 12px;
  }

  /* ── Invite & join flow ─────────────────────────────────────────── */

  /* Share / Join stack above every other sheet (e.g. Send Return Invite from Cluster). */
  .backdrop.invite-layer {
    z-index: 45;
  }

  .join-body {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .invite-input {
    width: 100%;
    box-sizing: border-box;
    resize: none;
    padding: 9px 11px;
    border-radius: var(--radius-sm);
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    color: var(--text);
    font-size: 12.5px;
    line-height: 1.4;
    outline: none;
    user-select: text;
  }

  .invite-input:focus {
    border-color: var(--accent);
    box-shadow: 0 0 0 3px rgba(0, 113, 227, 0.18);
  }

  .invite-input:disabled {
    opacity: 0.7;
  }

  .invite-check {
    display: flex;
    align-items: flex-start;
    gap: 8px;
    padding: 8px 11px;
    border-radius: 9px;
    font-size: 12.5px;
    line-height: 1.45;
    background: var(--bg-subtle);
    color: var(--text-secondary);
  }

  .invite-check.ok {
    background: rgba(40, 167, 69, 0.12);
    color: var(--text);
  }

  .invite-check.bad {
    background: rgba(220, 38, 38, 0.1);
    color: var(--red);
  }

  .invite-check-icon {
    width: 15px;
    height: 15px;
    flex-shrink: 0;
    margin-top: 1px;
  }

  .invite-check.ok .invite-check-icon {
    color: var(--green);
  }

  .invite-spinner {
    display: inline-block;
    width: 12px;
    height: 12px;
    flex-shrink: 0;
    margin-top: 2px;
    border-radius: 50%;
    border: 2px solid color-mix(in srgb, currentColor 25%, transparent);
    border-top-color: currentColor;
    animation: invite-spin 0.8s linear infinite;
  }

  @keyframes invite-spin {
    to {
      transform: rotate(360deg);
    }
  }

  .join-consent {
    display: flex;
    align-items: flex-start;
    gap: 9px;
    padding: 9px 11px;
    border: 1px solid var(--border);
    border-radius: 9px;
    cursor: pointer;
    font-size: 13px;
  }

  .join-consent input {
    margin-top: 3px;
    accent-color: var(--accent);
  }

  .join-consent-title {
    display: block;
    font-weight: 600;
  }

  .join-consent-note {
    margin: 0;
  }

  .join-stepper {
    list-style: none;
    margin: 2px 0 0;
    padding: 0;
    display: grid;
    grid-template-columns: repeat(3, minmax(0, 1fr));
    gap: 6px;
  }

  .join-step {
    display: flex;
    align-items: center;
    gap: 7px;
    min-width: 0;
    padding: 7px 8px;
    border-radius: 9px;
    background: var(--bg-subtle);
    color: var(--text-secondary);
    font-size: 12px;
    font-weight: 500;
  }

  .join-step-mark {
    width: 20px;
    height: 20px;
    flex-shrink: 0;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: 50%;
    border: 1.5px solid color-mix(in srgb, currentColor 45%, transparent);
    font-size: 11px;
    font-weight: 700;
  }

  .join-step-mark svg {
    width: 13px;
    height: 13px;
  }

  .join-step-mark .invite-spinner {
    margin: 0;
    width: 10px;
    height: 10px;
  }

  .join-step-label {
    min-width: 0;
    line-height: 1.25;
  }

  .join-step.active {
    color: var(--accent);
    background: color-mix(in srgb, var(--accent) 10%, transparent);
  }

  .join-step.done {
    color: var(--green);
    background: rgba(40, 167, 69, 0.12);
  }

  .join-step.done .join-step-mark {
    border-color: transparent;
    background: var(--green);
    color: #ffffff;
  }

  .join-step.failed {
    color: var(--red);
    background: rgba(220, 38, 38, 0.1);
  }

  .join-step.failed .join-step-mark {
    border-color: transparent;
    background: var(--red);
    color: #ffffff;
  }

  .invite-roles {
    display: grid;
    gap: 8px;
  }

  .invite-role {
    display: flex;
    align-items: flex-start;
    gap: 10px;
    width: 100%;
    padding: 10px 12px;
    text-align: left;
    border-radius: 11px;
    border: 1.5px solid var(--border);
    background: var(--bg-elevated);
  }

  .invite-role.selected {
    border-color: var(--accent);
    background: color-mix(in srgb, var(--accent) 7%, var(--bg-elevated));
  }

  .invite-role-radio,
  .audience-radio {
    width: 16px;
    height: 16px;
    flex-shrink: 0;
    margin-top: 2px;
    border-radius: 50%;
    border: 1.5px solid color-mix(in srgb, var(--text-secondary) 60%, transparent);
    background: var(--bg-elevated);
  }

  .invite-role.selected .invite-role-radio,
  .audience-option.selected .audience-radio {
    border: 5px solid var(--accent);
  }

  .invite-role-text {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
  }

  .invite-role-title {
    display: flex;
    align-items: center;
    gap: 7px;
    font-weight: 600;
    font-size: 13.5px;
  }

  .invite-role-badge {
    font-size: 10.5px;
    font-weight: 600;
    padding: 1px 7px;
    border-radius: 999px;
    background: rgba(40, 167, 69, 0.16);
    color: var(--green);
  }

  .invite-role-for {
    font-size: 12px;
    font-weight: 500;
    color: var(--text);
  }

  .invite-role-desc {
    font-size: 12.5px;
    color: var(--text-secondary);
  }

  .invite-link-block {
    display: flex;
    flex-direction: column;
    gap: 5px;
    transition: opacity 120ms ease;
  }

  .invite-link-block.minting {
    opacity: 0.45;
  }

  .invite-meta {
    font-size: 11.5px;
    color: var(--text-secondary);
  }

  .invite-hint {
    margin: -4px 0 0;
  }

  .invite-note {
    margin: 0;
    padding: 8px 11px;
    border-radius: 9px;
    font-size: 12.5px;
    background: rgba(217, 119, 6, 0.12);
    color: var(--amber);
  }

  .invite-live {
    display: flex;
    align-items: center;
    gap: 9px;
    padding: 10px 12px;
    border-radius: 10px;
    font-size: 13px;
  }

  .invite-live.waiting {
    background: var(--bg-subtle);
    color: var(--text-secondary);
  }

  .invite-live.connected {
    background: rgba(40, 167, 69, 0.14);
    border: 1px solid rgba(40, 167, 69, 0.32);
    color: var(--text);
  }

  .invite-live.connected strong {
    display: block;
    color: var(--green);
  }

  .invite-live.expired {
    background: rgba(217, 119, 6, 0.12);
    color: var(--amber);
  }

  .invite-live-icon {
    width: 18px;
    height: 18px;
    flex-shrink: 0;
    color: var(--green);
  }

  .invite-live-sub {
    display: block;
    font-size: 12px;
    color: var(--text-secondary);
  }

  .invite-live-dot {
    width: 8px;
    height: 8px;
    flex-shrink: 0;
    border-radius: 50%;
    background: var(--accent);
    animation: invite-pulse 1.4s ease-in-out infinite;
  }

  @keyframes invite-pulse {
    0%,
    100% {
      opacity: 1;
      box-shadow: 0 0 0 0 color-mix(in srgb, var(--accent) 45%, transparent);
    }
    50% {
      opacity: 0.55;
      box-shadow: 0 0 0 5px color-mix(in srgb, var(--accent) 0%, transparent);
    }
  }

  .invite-raw-btn {
    margin-right: auto;
    font-size: 12.5px;
    color: var(--text-secondary);
  }

  /* ── Phase 2 pairing: Spoken Code, Nearby on Wi-Fi, 6-digit SAS ── */

  .share-modes button {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    gap: 6px;
    padding: 6px 8px;
    font-size: 12.5px;
    font-weight: 500;
    color: var(--text-secondary);
  }

  .share-modes button.active {
    color: var(--text);
  }

  .share-modes svg {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
  }

  .pair-code {
    padding: 14px 12px;
    border-radius: 12px;
    background: var(--bg-subtle);
    font-size: 26px;
    font-weight: 650;
    letter-spacing: 0.04em;
    text-align: center;
    overflow-wrap: anywhere;
  }

  .nearby-section {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding-bottom: 12px;
    border-bottom: 1px solid var(--border);
  }

  .nearby-head {
    display: flex;
    align-items: center;
    gap: 7px;
    font-size: 13px;
    font-weight: 600;
  }

  .nearby-head svg {
    width: 15px;
    height: 15px;
    color: var(--accent);
  }

  .nearby-self {
    margin-left: auto;
    font-size: 11px;
    font-weight: 500;
    color: var(--muted);
  }

  .nearby-note {
    margin: 0;
  }

  .nearby-list {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 6px;
    max-height: 220px;
    overflow-y: auto;
  }

  .nearby-row {
    display: flex;
    align-items: center;
    gap: 10px;
    padding: 8px 10px;
    border: 1px solid var(--border);
    border-radius: 10px;
  }

  .nearby-icon {
    width: 30px;
    height: 30px;
    flex-shrink: 0;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: 8px;
    background: var(--bg-subtle);
    color: var(--text-secondary);
  }

  .nearby-icon svg {
    width: 17px;
    height: 17px;
  }

  .nearby-text {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 1px;
  }

  .nearby-label {
    font-size: 13px;
    font-weight: 600;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .nearby-sub {
    font-size: 11.5px;
    color: var(--text-secondary);
  }

  .nearby-pair-btn {
    flex-shrink: 0;
    padding: 5px 14px;
    font-size: 12.5px;
  }

  /* The SAS sheet stacks above Share / Join, below toasts. */
  .backdrop.sas-layer {
    z-index: 50;
  }

  .modal.sas-sheet {
    max-width: 420px;
  }

  .sas-device {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .sas-code {
    padding: 10px 0 2px;
    font-size: 44px;
    font-weight: 700;
    letter-spacing: 0.08em;
    line-height: 1.1;
    text-align: center;
    font-variant-numeric: tabular-nums;
    transition: opacity 160ms ease;
  }

  .sas-code.dim {
    opacity: 0.5;
  }

  .sas-sub {
    margin: -6px 0 0;
    font-size: 13px;
    text-align: center;
    color: var(--text-secondary);
  }

  .sas-role {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 4px;
    text-align: center;
  }

  .sas-role .row-help {
    margin: 0;
  }

  .sas-role-badge {
    padding: 3px 10px;
    border-radius: 999px;
    font-size: 12px;
    font-weight: 600;
    background: var(--bg-subtle);
    color: var(--text);
  }

  .sas-role-badge.mutual {
    background: rgba(40, 167, 69, 0.16);
    color: var(--green);
  }

  button.chip.return-invite-btn {
    border-color: transparent;
    background: color-mix(in srgb, var(--accent) 14%, transparent);
    color: var(--accent);
    font-weight: 600;
    cursor: pointer;
  }

  button.chip.return-invite-btn:hover:not(:disabled) {
    background: color-mix(in srgb, var(--accent) 22%, transparent);
  }

  .join-toast {
    position: fixed;
    top: 58px;
    left: 50%;
    transform: translateX(-50%);
    z-index: 61;
    display: flex;
    align-items: center;
    gap: 11px;
    width: min(520px, calc(100vw - 32px));
    padding: 11px 12px 11px 14px;
    border-radius: 14px;
    background: var(--bg-elevated);
    border: 1px solid rgba(40, 167, 69, 0.45);
    box-shadow: 0 14px 36px rgba(0, 0, 0, 0.22);
    animation: join-toast-in 220ms ease-out;
  }

  @keyframes join-toast-in {
    from {
      opacity: 0;
      transform: translate(-50%, -8px);
    }
    to {
      opacity: 1;
      transform: translate(-50%, 0);
    }
  }

  .join-toast-icon {
    width: 32px;
    height: 32px;
    flex-shrink: 0;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: 50%;
    background: var(--green);
    color: #ffffff;
  }

  .join-toast-icon svg {
    width: 17px;
    height: 17px;
  }

  .join-toast-text {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 1px;
    font-size: 12.5px;
    color: var(--text-secondary);
  }

  .join-toast-text strong {
    font-size: 13.5px;
    color: var(--text);
  }

  .join-toast-action {
    flex-shrink: 0;
    padding: 5px 11px;
    font-size: 12.5px;
  }

  .join-toast-close {
    flex-shrink: 0;
    padding: 4px;
    display: inline-flex;
  }

  .join-toast-close svg {
    width: 14px;
    height: 14px;
  }

  /* ── Settings → Sharing ─────────────────────────────────────────── */

  .share-audience {
    gap: 10px;
  }

  .share-audience-title {
    margin: 0;
    font-size: 15px;
    font-weight: 650;
  }

  .share-truth-row {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .share-truth-pill {
    display: inline-block;
    padding: 5px 11px;
    border-radius: 999px;
    font-size: 12px;
    font-weight: 500;
    line-height: 1.4;
    background: var(--bg-subtle);
    color: var(--text-secondary);
  }

  .share-truth-pill.live {
    background: rgba(40, 167, 69, 0.14);
    color: var(--green);
  }

  .share-truth-pill.paused {
    background: rgba(217, 119, 6, 0.14);
    color: var(--amber);
  }

  .audience-list {
    display: grid;
    gap: 8px;
  }

  .audience-option {
    border: 1.5px solid var(--border);
    border-radius: 12px;
    background: var(--bg-elevated);
    overflow: hidden;
  }

  .audience-option.selected {
    border-color: var(--accent);
    background: color-mix(in srgb, var(--accent) 6%, var(--bg-elevated));
  }

  .audience-option.public.selected {
    border-color: var(--green);
    background: color-mix(in srgb, var(--green) 7%, var(--bg-elevated));
  }

  .audience-select {
    display: flex;
    align-items: flex-start;
    gap: 11px;
    width: 100%;
    padding: 11px 12px;
    text-align: left;
    border: none;
    border-radius: 0;
    background: transparent;
  }

  button.audience-select:hover:not(:disabled) {
    background: var(--bg-subtle);
  }

  .audience-icon {
    width: 30px;
    height: 30px;
    flex-shrink: 0;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    border-radius: 8px;
    background: var(--bg-subtle);
    color: var(--text-secondary);
  }

  .audience-option.selected .audience-icon {
    background: var(--accent);
    color: #ffffff;
  }

  .audience-option.public.selected .audience-icon {
    background: var(--green);
  }

  .audience-icon svg {
    width: 16px;
    height: 16px;
  }

  .audience-text {
    flex: 1;
    min-width: 0;
    display: flex;
    flex-direction: column;
    gap: 3px;
  }

  .audience-name {
    display: flex;
    flex-wrap: wrap;
    align-items: baseline;
    gap: 4px 8px;
    font-size: 13.5px;
    font-weight: 600;
    color: var(--text);
  }

  .audience-meta {
    font-size: 12px;
    font-weight: 500;
    color: var(--text-secondary);
  }

  .audience-optin {
    font-size: 10.5px;
    font-weight: 600;
    padding: 1px 7px;
    border-radius: 999px;
    background: rgba(217, 119, 6, 0.14);
    color: var(--amber);
  }

  .audience-desc {
    font-size: 12.5px;
    font-weight: 400;
    line-height: 1.45;
    color: var(--text-secondary);
  }

  .audience-actions {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    padding: 0 12px 10px 53px;
  }

  .audience-actions button {
    padding: 5px 10px;
    font-size: 12.5px;
    color: var(--accent);
  }

  .audience-switch {
    flex-shrink: 0;
    min-width: 52px;
  }

  .audience-switch.on {
    background: var(--green);
    border-color: transparent;
    color: #ffffff;
  }

  .audience-switch.on:hover:not(:disabled) {
    background: color-mix(in srgb, var(--green) 88%, #000000);
  }

  .card.compact.fine-tune {
    padding: 0;
    gap: 0;
  }

  .fine-tune-summary {
    display: flex;
    align-items: center;
    gap: 7px;
    padding: 11px 14px;
    cursor: pointer;
    list-style: none;
    user-select: none;
  }

  .fine-tune-summary::-webkit-details-marker {
    display: none;
  }

  .fine-tune[open] .mesh-chevron {
    transform: rotate(90deg);
  }

  .fine-tune-title {
    font-weight: 600;
    white-space: nowrap;
  }

  .fine-tune-meta {
    margin-left: auto;
    min-width: 0;
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
    font-size: 12px;
    color: var(--text-secondary);
  }

  .fine-tune-body {
    padding: 2px 14px 14px;
    border-top: 1px solid var(--border);
  }

  .fine-tune-body .divider {
    margin: 10px 0;
  }

  .fine-tune-body > .toggle-row:first-child {
    margin-top: 12px;
  }

  .link-btn {
    padding: 0;
    border: none;
    background: none;
    color: var(--accent);
    font: inherit;
    cursor: pointer;
  }

  .link-btn:hover:not(:disabled) {
    background: none;
    text-decoration: underline;
  }

  @media (prefers-reduced-motion: reduce) {
    .invite-spinner,
    .invite-live-dot,
    .join-toast {
      animation: none;
    }
  }
</style>
