<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import {
    lucidApi,
    type TelemetryCirclePeer,
    type TelemetryHelper,
    type TelemetryHelperHydration,
    type TelemetryPayload,
    type TelemetryRequest,
  } from "./api";
  import { formatBytes } from "./format";
  import {
    CHART_METRICS,
    TIME_RANGES,
    buildRoundTripChart,
    callerLabel,
    classifyRequestCaller,
    describeWindow,
    formatChartAxisValue,
    formatClockTick,
    formatRequestRouteBadge,
    type CallerFilter,
    type ChartMetricKey,
    type RoundTripBucket,
    type RoundTripPoint,
    type TimeRangeKey,
  } from "./monitorChart";

  /** `docked`: the right panel of the main window instead of a window of its own. */
  let { docked = false, onClose }: { docked?: boolean; onClose?: () => void } = $props();

  const POLL_MS = 250;
  const HISTORY_LEN = 60;

  interface HelperSeries {
    label: string;
    slicePct: number | null;
    slices: number | null;
    backend: string | null;
    layers: number | null;
    path: string;
    rttMs: number | null;
    activeTunnels: number;
    txRate: number;
    rxRate: number;
    txTotal: number;
    rxTotal: number;
    dedupHits: number;
    dedupSavedBytes: number;
    hydration: TelemetryHelperHydration | null;
    txHistory: number[];
    rxHistory: number[];
  }

  let telemetry = $state<TelemetryPayload | null>(null);
  let error = $state<string | null>(null);
  let viewMode = $state<"metrics" | "flow">("flow");
  let flowScaleToFit = $state(false);
  let tokHistory = $state<number[]>(Array(HISTORY_LEN).fill(0));
  let helperSeries = $state<HelperSeries[]>([]);
  let cancellingLoad = $state(false);
  let alwaysOnTop = $state(false);
  let dockError = $state<string | null>(null);
  let rtRange = $state<TimeRangeKey>("15m");
  let rtMetric = $state<ChartMetricKey>("activity");
  let rtCallerFilter = $state<CallerFilter>("all");
  let rtNowMs = $state<number>(Date.now());
  let hoveredPoint = $state<RoundTripPoint | null>(null);
  let hoveredBucket = $state<RoundTripBucket | null>(null);

  async function toggleAlwaysOnTop() {
    const next = !alwaysOnTop;
    alwaysOnTop = next;
    try {
      await lucidApi.setMonitorAlwaysOnTop(next);
    } catch {
      alwaysOnTop = !next;
    }
  }

  async function toggleDocked() {
    dockError = null;
    try {
      // On success this view closes and the other one opens.
      await lucidApi.setMonitorDocked(!docked);
    } catch (err) {
      dockError = err instanceof Error ? err.message : String(err);
    }
  }

  let prevSampleMs: number | null = null;
  let prevHelperBytes = new Map<string, { tx: number; rx: number }>();
  let pollTimer: ReturnType<typeof setInterval> | null = null;
  let inFlightPoll = false;

  function sliceCount(value: number | null | undefined): number | null {
    return typeof value === "number" && Number.isSafeInteger(value) && value >= 0 ? value : null;
  }

  function formatRate(bytesPerSec: number): string {
    if (!Number.isFinite(bytesPerSec) || bytesPerSec <= 0) return "0 B/s";
    if (bytesPerSec < 1024) return `${Math.round(bytesPerSec)} B/s`;
    if (bytesPerSec < 1024 * 1024) return `${(bytesPerSec / 1024).toFixed(1)} KB/s`;
    return `${(bytesPerSec / (1024 * 1024)).toFixed(2)} MB/s`;
  }

  function formatMs(ms: number | null | undefined): string {
    if (ms === null || ms === undefined || !Number.isFinite(ms)) return "—";
    if (ms >= 1000) return `${(ms / 1000).toFixed(2)}s`;
    return `${Math.round(ms)}ms`;
  }

  function routeBadge(route: string | null | undefined, helperCount: number): string {
    if (route === "public-pool") return "Public Pool";
    if (route === "trusted-circle-sharded") {
      return helperCount > 0 ? `${helperCount + 1}-GPU Sharded` : "Sharded";
    }
    if (route === "peer") return "Circle Peer";
    if (route === "local") return "Local GPU";
    return "Routing";
  }

  function hubStatusLabel(req: TelemetryRequest): string {
    if (req.phase === "resolving") return "Routing";
    if (req.phase === "error") {
      if (req.route === "peer") return "Circle Peer · Error";
      if (req.route === "public-pool") return "Public Pool · Error";
      return "Error";
    }
    switch (req.trust_label) {
      case "remote-receipt-verified":
        return req.route === "public-pool" ? "Public Pool · Verified" : "Circle Peer · Verified";
      case "remote-spot-checked":
        return req.route === "public-pool"
          ? "Public Pool · Spot-checked"
          : "Circle Peer · Spot-checked";
      case "remote-pending":
        return req.route === "public-pool"
          ? "Public Pool · Streaming"
          : "Circle Peer · Streaming";
      default:
        return req.trust_label ?? routeBadge(req.route, helperCount);
    }
  }

  function formatBackendName(backend: string | null | undefined): string | null {
    if (!backend) return null;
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

  function formatLayersShort(layers: number | null | undefined, total: number | null | undefined): string | null {
    if (typeof layers !== "number" || layers <= 0) return null;
    return typeof total === "number" && total > 0 ? `${layers}/${total}L` : `${layers}L`;
  }

  function flowPathBadge(path: string, rttMs: number | null = null): string {
    switch (path) {
      case "direct":
        if (rttMs !== null) {
          return rttMs > 35 ? `WAN ${rttMs}ms` : `LAN ${rttMs}ms`;
        }
        return "LAN";
      case "dcutr":
        return rttMs !== null ? `DCUtR ${rttMs}ms` : "DCUtR";
      case "relayed":
        return rttMs !== null ? `Relay ${rttMs}ms` : "Relay";
      default:
        return "Offline";
    }
  }

  function pathBadge(path: string): string {
    switch (path) {
      case "direct":
        return "Direct LAN";
      case "dcutr":
        return "Direct (DCUtR)";
      case "relayed":
        return "Relayed";
      default:
        return "Offline";
    }
  }

  function pushSample(arr: number[], value: number): number[] {
    const next = arr.slice(1);
    next.push(value);
    return next;
  }

  async function pollOnce() {
    if (inFlightPoll) return;
    inFlightPoll = true;
    try {
      const data = await lucidApi.getTelemetry();
      telemetry = data;
      rtNowMs = Date.now();
      error = null;

      const nowMs = data.timestamp_ms || Date.now();
      const dtSec = prevSampleMs ? Math.max((nowMs - prevSampleMs) / 1000, 0.05) : POLL_MS / 1000;
      prevSampleMs = nowMs;

      // Aggregate live tok/s across active streaming requests.
      const liveTokS = data.active_requests.reduce(
        (sum, req) => sum + (req.phase === "streaming" ? req.tok_per_s : 0),
        0,
      );
      tokHistory = pushSample(tokHistory, liveTokS);

      // Update per-helper TX/RX throughput history (zero PeerIds / IPs).
      const prevMap = new Map(helperSeries.map((h) => [h.label, h]));
      helperSeries = data.cluster.helpers.map((helper: TelemetryHelper) => {
        const prevBytes = prevHelperBytes.get(helper.label);
        const txDelta = prevBytes ? Math.max(0, helper.tx_bytes - prevBytes.tx) : 0;
        const rxDelta = prevBytes ? Math.max(0, helper.rx_bytes - prevBytes.rx) : 0;
        prevHelperBytes.set(helper.label, { tx: helper.tx_bytes, rx: helper.rx_bytes });

        const txRate = prevBytes ? txDelta / dtSec : 0;
        const rxRate = prevBytes ? rxDelta / dtSec : 0;
        const existing = prevMap.get(helper.label);
        return {
          label: helper.label,
          slicePct: helper.slice_pct,
          slices: sliceCount(helper.slices),
          backend: helper.backend ?? null,
          layers: typeof helper.layers === "number" && helper.layers >= 0 ? helper.layers : null,
          path: helper.path,
          rttMs: typeof helper.rtt_ms === "number" ? helper.rtt_ms : null,
          activeTunnels: helper.active_tunnels,
          txRate,
          rxRate,
          txTotal: helper.tx_bytes,
          rxTotal: helper.rx_bytes,
          dedupHits: helper.dedup_hits ?? 0,
          dedupSavedBytes: helper.dedup_saved_bytes ?? 0,
          hydration: helper.hydration ?? null,
          txHistory: pushSample(existing?.txHistory ?? Array(HISTORY_LEN).fill(0), txRate),
          rxHistory: pushSample(existing?.rxHistory ?? Array(HISTORY_LEN).fill(0), rxRate),
        };
      });
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      inFlightPoll = false;
    }
  }

  async function cancelActiveLoad() {
    if (cancellingLoad) return;
    cancellingLoad = true;
    try {
      await lucidApi.cancelModelActivation();
      await pollOnce();
    } catch (err) {
      error = err instanceof Error ? err.message : String(err);
    } finally {
      cancellingLoad = false;
    }
  }

  onMount(() => {
    void pollOnce();
    pollTimer = setInterval(() => {
      if (docked && document.hidden) return;
      void pollOnce();
    }, POLL_MS);
  });

  onDestroy(() => {
    if (pollTimer) clearInterval(pollTimer);
  });

  let activeReq = $derived<TelemetryRequest | null>(telemetry?.active_requests[0] ?? null);
  let anyHelperHydrating = $derived(
    helperSeries.some((h) => h.hydration?.state === "hydrating"),
  );
  let hasCancellableLoad = $derived(
    anyHelperHydrating ||
      Boolean(
        telemetry?.active_requests.some(
          (req) =>
            req.total_ms === null &&
            (req.endpoint === "activate" ||
              req.phase === "loading" ||
              req.phase === "hydrating"),
        ),
      ),
  );
  let latestReq = $derived<TelemetryRequest | null>(
    activeReq ?? telemetry?.recent_requests[0] ?? null,
  );
  let isCircleClient = $derived(latestReq?.endpoint === "circle");
  let isPublicClient = $derived(
    latestReq?.endpoint === "public" || latestReq?.route === "public-pool",
  );
  let isRemoteClient = $derived(isCircleClient || isPublicClient);
  let isRemoteDelegated = $derived(latestReq?.route === "peer");

  let rtChart = $derived.by(() =>
    buildRoundTripChart(
      telemetry?.active_requests ?? [],
      telemetry?.recent_requests ?? [],
      rtRange,
      rtMetric,
      rtCallerFilter,
      rtNowMs,
    ),
  );

  // The chart is drawn at its real width, so its labels stay readable in a
  // narrow panel.
  let rtChartWidth = $state(0);
  let rtSvgW = $derived(rtChartWidth > 0 ? rtChartWidth : 520);
  const RT_SVG_H = 128;
  const RT_PAD_L = 42;
  const RT_PAD_R = 10;
  const RT_PAD_T = 10;
  const RT_PAD_B = 22;
  let rtPlotW = $derived(Math.max(1, rtSvgW - RT_PAD_L - RT_PAD_R));
  const RT_PLOT_H = RT_SVG_H - RT_PAD_T - RT_PAD_B;

  function rtY(value: number, maxY: number): number {
    const frac = maxY > 0 ? Math.max(0, Math.min(1, value / maxY)) : 0;
    return RT_PAD_T + RT_PLOT_H * (1 - frac);
  }

  let rtLinePoints = $derived.by(() => {
    if (rtMetric === "activity" || rtChart.points.length < 2) return "";
    return rtChart.points
      .map(
        (p) =>
          `${(RT_PAD_L + p.xFrac * rtPlotW).toFixed(1)},${rtY(p.value, rtChart.maxY).toFixed(1)}`,
      )
      .join(" ");
  });

  let rtAreaPath = $derived.by(() => {
    if (rtMetric === "activity" || rtChart.points.length < 2) return "";
    const coords = rtChart.points.map((p) => ({
      x: RT_PAD_L + p.xFrac * rtPlotW,
      y: rtY(p.value, rtChart.maxY),
    }));
    const baseline = RT_PAD_T + RT_PLOT_H;
    const head = `M ${coords[0].x.toFixed(1)} ${baseline.toFixed(1)} L ${coords[0].x.toFixed(1)} ${coords[0].y.toFixed(1)}`;
    const body = coords
      .slice(1)
      .map((c) => `L ${c.x.toFixed(1)} ${c.y.toFixed(1)}`)
      .join(" ");
    const tail = `L ${coords[coords.length - 1].x.toFixed(1)} ${baseline.toFixed(1)} Z`;
    return `${head} ${body} ${tail}`;
  });
  let activeStageIndex = $derived.by(() => {
    if (!latestReq) return -1;
    switch (latestReq.phase) {
      case "routing":
      case "queued":
        return 1;
      case "loading":
        return 2;
      case "streaming":
        return 3;
      case "done":
        return 4;
      default:
        return 0;
    }
  });
  let currentTokS = $derived(tokHistory.at(-1) ?? 0);
  let peakTokS = $derived(Math.max(1, ...tokHistory));
  let totalHelperRate = $derived(
    helperSeries.reduce((sum, h) => sum + h.txRate + h.rxRate, 0),
  );
  let helperCount = $derived(telemetry?.cluster.helpers.length ?? 0);
  let circlePeers = $derived<TelemetryCirclePeer[]>(telemetry?.cluster.circle_peers ?? []);
  let onlineCirclePeerCount = $derived(circlePeers.filter((p) => p.online).length);
  let activeHelperCount = $derived.by(() => {
    const participating = helperSeries.filter(
      (h) => (h.slices ?? 0) > 0 || h.activeTunnels > 0,
    ).length;
    return participating > 0 ? participating : helperCount;
  });
  let localPct = $derived<number | null>(telemetry?.cluster.local_slice_pct ?? null);
  let totalLayers = $derived<number | null>(telemetry?.cluster.total_layers ?? null);
  let localLayers = $derived<number | null>(telemetry?.cluster.local_layers ?? null);
  let localSlices = $derived.by(() => {
    if (helperSeries.some((helper) => helper.slices === null)) return null;
    return (
      sliceCount(telemetry?.cluster.local_slices) ??
      sliceCount(telemetry?.local_slices) ??
      sliceCount(activeReq?.local_slices)
    );
  });
  let telemetryQuorum = $derived(
    telemetry?.quorum ?? telemetry?.cluster.quorum ?? activeReq?.quorum ?? null,
  );
  let localBackend = $derived((telemetry?.cluster.local_backend ?? "local").toUpperCase());
  let localExcluded = $derived(Boolean(telemetry?.cluster.local_excluded));
  let localActive = $derived(
    Boolean(
      activeReq &&
        (activeReq.route === "local" || activeReq.route === "trusted-circle-sharded"),
    ),
  );
  let localReady = $derived(
    !isRemoteDelegated &&
      !localExcluded &&
      Boolean(
        (localSlices ?? 0) > 0 ||
          (telemetry?.cluster.resident_models.length ?? 0) > 0 ||
          latestReq?.route === "local" ||
          latestReq?.route === "trusted-circle-sharded",
      ),
  );
  let latestVerified = $derived(
    latestReq?.phase === "done" &&
      (latestReq.trust_label === "local" ||
        latestReq.trust_label === "trusted-circle-sharded" ||
        latestReq.trust_label === "remote-receipt-verified" ||
        latestReq.trust_label === "remote-spot-checked"),
  );
  // Slot-queue counters (absent on daemons without a queue).
  let queue = $derived(telemetry?.queue ?? null);
  let queuedWaiting = $derived(queue?.queued ?? 0);
  let queuedReq = $derived(activeReq?.phase === "queued" ? activeReq : null);

  function queuedLabel(req: TelemetryRequest): string {
    const position = req.queue_position;
    return typeof position === "number" && Number.isInteger(position) && position >= 1
      ? `queued (#${position})`
      : "queued";
  }

  function formatSliceCount(slices: number): string {
    return slices === 1 ? "1 slice" : `${slices} slices`;
  }

  function quorumPillText(
    q: { required: number; online: number; state: string },
    compact = false,
  ): string {
    if (compact || q.state === "ready") {
      return `${q.online} / ${q.required} slices`;
    }
    return `${q.online} / ${q.required} slices · ${q.state}`;
  }

  interface FlowNode {
    key: string;
    label: string;
    isLocal: boolean;
    isCirclePeer?: boolean;
    online?: boolean;
    slicePct: number | null;
    slices: number | null;
    backend: string | null;
    layers: number | null;
    path: string;
    pathText: string;
    activeTunnels: number;
    txRate: number;
    rxRate: number;
    txTotal: number;
    rxTotal: number;
    dedupHits: number;
    dedupSavedBytes: number;
    hydration: TelemetryHelperHydration | null;
    x: number;
    width: number;
  }

  let flowNodes = $derived.by<FlowNode[]>(() => {
    const remoteItems: Omit<FlowNode, "x" | "width">[] = isRemoteDelegated
      ? [
          {
            key: "delegated-remote-peer",
            label: "Circle Peer",
            isLocal: false,
            isCirclePeer: true,
            online: true,
            slicePct: null,
            slices: null,
            backend: null,
            layers: null,
            path: "direct",
            pathText:
              latestReq?.trust_label === "remote-receipt-verified"
                ? "Trusted Circle · Verified"
                : "Trusted Circle · Delegated",
            activeTunnels: 1,
            txRate: 0,
            rxRate: 0,
            txTotal: 0,
            rxTotal: 0,
            dedupHits: 0,
            dedupSavedBytes: 0,
            hydration: null,
          },
        ]
      : helperSeries.length > 0
        ? helperSeries.map((h) => {
            const backendLabel = formatBackendName(h.backend);
            const pathLabel = flowPathBadge(h.path, h.rttMs);
            const layersLabel = formatLayersShort(h.layers, totalLayers);
            return {
              key: h.label,
              label: h.label,
              isLocal: false,
              isCirclePeer: false,
              online: h.path !== "unknown" && h.path !== "offline",
              slicePct: h.slicePct,
              slices: localSlices === null ? null : h.slices,
              backend: h.backend,
              layers: h.layers,
              path: h.path,
              pathText: [backendLabel, layersLabel, pathLabel].filter(Boolean).join(" · "),
              activeTunnels: h.activeTunnels,
              txRate: h.txRate,
              rxRate: h.rxRate,
              txTotal: h.txTotal,
              rxTotal: h.rxTotal,
              dedupHits: h.dedupHits,
              dedupSavedBytes: h.dedupSavedBytes,
              hydration: h.hydration,
            };
          })
        : (() => {
            const onlinePeers = circlePeers.filter((p) => p.online);
            const offlinePeers = circlePeers.filter((p) => !p.online);
            const ordered =
              circlePeers.length <= 3
                ? [...onlinePeers, ...offlinePeers]
                : onlinePeers.slice(0, 3);
            const rows: Omit<FlowNode, "x" | "width">[] = ordered.map((peer, idx) => ({
              key: `circle-${idx}-${peer.label}`,
              label: peer.label,
              isLocal: false,
              isCirclePeer: true,
              online: peer.online,
              slicePct: null,
              slices: null,
              backend: null,
              layers: null,
              path: peer.path,
              pathText: peer.online ? `Circle · ${flowPathBadge(peer.path)}` : "Circle · Offline",
              activeTunnels: peer.online ? 1 : 0,
              txRate: 0,
              rxRate: 0,
              txTotal: 0,
              rxTotal: 0,
              dedupHits: 0,
              dedupSavedBytes: 0,
              hydration: null,
            }));
            const hiddenOnline = Math.max(0, onlinePeers.length - ordered.filter((p) => p.online).length);
            const collapsedOffline =
              circlePeers.length > 3 ? offlinePeers.length + hiddenOnline : 0;
            if (collapsedOffline > 0) {
              rows.push({
                key: "circle-collapsed-offline",
                label: `+${collapsedOffline} more`,
                isLocal: false,
                isCirclePeer: true,
                online: hiddenOnline > 0,
                slicePct: null,
                slices: null,
                backend: null,
                layers: null,
                path: hiddenOnline > 0 ? "direct" : "offline",
                pathText:
                  hiddenOnline > 0
                    ? `${hiddenOnline} online · ${offlinePeers.length} offline`
                    : `${offlinePeers.length} offline`,
                activeTunnels: hiddenOnline > 0 ? 1 : 0,
                txRate: 0,
                rxRate: 0,
                txTotal: 0,
                rxTotal: 0,
                dedupHits: 0,
                dedupSavedBytes: 0,
                hydration: null,
              });
            }
            return rows;
          })();
    const items: Omit<FlowNode, "x" | "width">[] = [
      ...remoteItems,
      {
        key: "local",
        label: localExcluded
          ? "Coordinator"
          : localSlices !== null
            ? "This Device"
            : `This Device · ${localBackend}`,
        isLocal: true,
        isCirclePeer: false,
        online: true,
        slicePct: localExcluded ? 0 : localPct,
        slices: localExcluded ? 0 : localSlices,
        backend: localBackend,
        layers: localExcluded ? 0 : localLayers,
        path: "local",
        pathText: localExcluded
          ? "Helpers only · 0 layers"
          : [
              formatBackendName(localBackend) ?? localBackend,
              formatLayersShort(localLayers, totalLayers),
              localPct !== null ? `${Math.round(localPct)}%` : null,
            ]
              .filter(Boolean)
              .join(" · "),
        activeTunnels: activeReq ? 1 : 0,
        txRate: 0,
        rxRate: 0,
        txTotal: 0,
        rxTotal: 0,
        dedupHits: 0,
        dedupSavedBytes: 0,
        hydration: null,
      },
    ];
    const totalWidth = 420;
    const pad = 10;
    const gap = 8;
    const count = items.length;
    const nodeW = Math.min(180, (totalWidth - pad * 2 - gap * (count - 1)) / count);
    const span = nodeW * count + gap * (count - 1);
    const startX = (totalWidth - span) / 2;
    return items.map((item, idx) => ({
      ...item,
      width: nodeW,
      x: startX + idx * (nodeW + gap) + nodeW / 2,
    }));
  });

  function truncateLabel(text: string, max: number): string {
    return text.length > max ? `${text.slice(0, max - 1)}…` : text;
  }

  function linkStrokeClass(node: FlowNode, dir: "tx" | "rx"): string {
    if (node.isLocal) {
      if (dir === "tx") {
        return localActive
          ? "flow-link local-live"
          : localReady
            ? "flow-link local-ready"
            : "flow-link local-idle";
      }
      return localActive
        ? "flow-link rx-live"
        : localReady
          ? "flow-link rx-ready"
          : "flow-link local-idle";
    }
    if (node.isCirclePeer) {
      if (!node.online || node.path === "unknown" || node.path === "offline") {
        return "flow-link offline";
      }
      const peerActive = Boolean(activeReq && activeReq.route === "peer");
      if (node.path === "relayed") {
        return peerActive ? "flow-link relayed-live" : "flow-link relayed";
      }
      if (dir === "tx") {
        return peerActive ? "flow-link tx-live" : "flow-link tx-ready";
      }
      return peerActive ? "flow-link rx-live" : "flow-link rx-ready";
    }
    if (node.path === "unknown" || node.path === "offline") {
      return "flow-link offline";
    }
    const participating = (node.slices ?? 0) > 0 || node.activeTunnels > 0;
    const shardedActive = Boolean(
      activeReq && activeReq.route === "trusted-circle-sharded" && participating,
    );
    if (node.path === "relayed") {
      return (dir === "tx" && node.txRate > 0) || shardedActive
        ? "flow-link relayed-live"
        : "flow-link relayed";
    }
    if (dir === "tx") {
      return node.txRate > 0 || shardedActive
        ? "flow-link tx-live"
        : participating
          ? "flow-link tx-ready"
          : "flow-link idle";
    }
    return node.rxRate > 0 || shardedActive
      ? "flow-link rx-live"
      : participating
        ? "flow-link rx-ready"
        : "flow-link idle";
  }

  // Dragging the docked panel must not move the main window.
  let dragRegion = $derived(docked ? undefined : "deep");

  const STAGES = [
    { key: "send", label: "Send" },
    { key: "route", label: "Route" },
    { key: "dist", label: "Distribute" },
    { key: "stream", label: "Stream" },
    { key: "done", label: "Verified" },
  ];
</script>

<div class="hud-root" class:docked>
<div class="hud" data-tauri-drag-region={dragRegion}>
  <header class="hud-header" data-tauri-drag-region={dragRegion}>
    <div class="header-lead" data-tauri-drag-region={dragRegion}></div>
    <div class="view-toggle" role="tablist" aria-label="Activity Monitor view" data-tauri-drag-region="false">
      <button
        class="toggle-btn"
        class:active={viewMode === "flow"}
        onclick={() => (viewMode = "flow")}
        role="tab"
        aria-selected={viewMode === "flow"}
        title="Live topology flowchart with connectors and links"
      >
        Flow
      </button>
      <button
        class="toggle-btn"
        class:active={viewMode === "metrics"}
        onclick={() => (viewMode = "metrics")}
        role="tab"
        aria-selected={viewMode === "metrics"}
        title="Live throughput charts and helper metrics"
      >
        Metrics
      </button>
    </div>
    <div class="header-trail" data-tauri-drag-region="false">
      {#if viewMode === "metrics"}
        <span class="privacy-tag" title="No prompts, replies, IPs, hostnames, or peer IDs are shown">
          Metadata only
        </span>
      {/if}
      {#if !docked}
        <button
          type="button"
          class="pin-btn"
          class:active={alwaysOnTop}
          onclick={toggleAlwaysOnTop}
          aria-pressed={alwaysOnTop}
          title={alwaysOnTop ? "Unpin window (stop keeping on top)" : "Pin Activity Monitor on top of other windows"}
        >
          <svg viewBox="0 0 16 16" width="12" height="12" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
            <path d="M5.5 2.5h5l-.8 3.6 2.1 2.1v1.3H4.2V8.2l2.1-2.1-.8-3.6Z" />
            <path d="M8 9.5V14" />
          </svg>
          <span class="pin-label">{alwaysOnTop ? "Pinned" : "Pin"}</span>
        </button>
      {/if}
      <button
        type="button"
        class="pin-btn"
        onclick={toggleDocked}
        aria-label={docked ? "Pop out" : "Dock"}
        title={docked ? "Open Activity Monitor in its own window" : "Show Activity Monitor inside the LUCID window, on the right"}
      >
        <svg viewBox="0 0 16 16" width="12" height="12" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          {#if docked}
            <path d="M9.5 2.5h4v4M13.5 2.5 8 8M7 3.5H3.5a1 1 0 0 0-1 1v8a1 1 0 0 0 1 1h8a1 1 0 0 0 1-1V9" />
          {:else}
            <rect x="2" y="3" width="12" height="10" rx="1.5" />
            <path d="M10 3v10" />
          {/if}
        </svg>
        <span class="pin-label">{docked ? "Pop out" : "Dock"}</span>
      </button>
      {#if docked}
        <button
          type="button"
          class="pin-btn close-btn"
          onclick={() => onClose?.()}
          aria-label="Close Activity Monitor"
          title="Close Activity Monitor"
        >
          <svg viewBox="0 0 16 16" width="12" height="12" fill="none" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" aria-hidden="true">
            <path d="m4 4 8 8M12 4l-8 8" />
          </svg>
        </button>
      {/if}
    </div>
  </header>

  {#if error}
    <div class="hud-error">{error}</div>
  {/if}
  {#if dockError}
    <div class="hud-error">{dockError}</div>
  {/if}

  {#if telemetry?.image_activity}
      {@const image = telemetry.image_activity}
      <section class="image-activity-card" aria-label="Image workload">
        <strong>LUMEN · {image.role === "helper" ? "Sharing image compute" : image.route === "distributed" ? "Trusted Circle image generation" : "Local image generation"}</strong>
        <span>{image.phase}{image.fraction != null ? ` · ${Math.round(image.fraction*100)}%` : ""}</span>
        {#if image.block_counts.length}
          <div>{image.block_counts.map((count,i) => `${i===0?"This device":`Helper ${i}`}: ${count} blocks`).join(" · ")}</div>
        {/if}
      </section>
    {/if}
  {#if viewMode === "flow"}
    <!-- Live Status Topology Flowchart (Metadata Only) -->
    <section class="panel flow-panel">
      <div class="panel-head">
        <span class="panel-label">Topology</span>
        <div class="panel-head-actions" data-tauri-drag-region="false">
          {#if hasCancellableLoad}
            <button
              type="button"
              class="cancel-load-btn"
              onclick={cancelActiveLoad}
              disabled={cancellingLoad}
              title="Abort in-flight model load or slice hydration"
            >
              {cancellingLoad ? "Stopping…" : "Cancel"}
            </button>
          {/if}
          <button
            type="button"
            class="flow-zoom-btn"
            class:active={flowScaleToFit}
            onclick={() => (flowScaleToFit = !flowScaleToFit)}
            title={flowScaleToFit
              ? "Return flowchart to native 100% scale"
              : "Scale flowchart to fill window width"}
            aria-label={flowScaleToFit
              ? "Return flowchart to native scale"
              : "Scale flowchart to fill window"}
            aria-pressed={flowScaleToFit}
          >
            {#if flowScaleToFit}
              <svg viewBox="0 0 16 16" width="12" height="12" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="M6 2.5v3.5H2.5M10 2.5v3.5h3.5M6 13.5V10H2.5M10 13.5V10h3.5" />
              </svg>
            {:else}
              <svg viewBox="0 0 16 16" width="12" height="12" fill="none" stroke="currentColor" stroke-width="1.6" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="M2.5 6V2.5H6M13.5 6V2.5H10M2.5 10v3.5H6M13.5 10v3.5H10" />
              </svg>
            {/if}
          </button>
          {#if latestReq}
            <span class="pill" class:sharded={latestReq.route === "trusted-circle-sharded"}>
              {routeBadge(latestReq.route, activeHelperCount)}
            </span>
          {:else}
            <span class="pill idle">Idle · Ready</span>
          {/if}
        </div>
      </div>

      <div class="flow-stage">
      <svg
        class="flow-svg"
        class:fit={flowScaleToFit}
        viewBox="0 0 420 338"
        role="img"
        aria-label="Live LUCID inference topology flowchart"
      >
        <defs>
          <marker id="arrow-send" viewBox="0 0 8 8" refX="6" refY="4" markerWidth="5" markerHeight="5" orient="auto">
            <path d="M0,1 L7,4 L0,7 z" fill="#ff6b63" />
          </marker>
          <marker id="arrow-tx" viewBox="0 0 8 8" refX="6" refY="4" markerWidth="5" markerHeight="5" orient="auto">
            <path d="M0,1 L7,4 L0,7 z" fill="#38bdf8" />
          </marker>
          <marker id="arrow-rx" viewBox="0 0 8 8" refX="6" refY="4" markerWidth="5" markerHeight="5" orient="auto">
            <path d="M0,1 L7,4 L0,7 z" fill="#34d399" />
          </marker>
          <marker id="arrow-dim" viewBox="0 0 8 8" refX="6" refY="4" markerWidth="5" markerHeight="5" orient="auto">
            <path d="M0,1 L7,4 L0,7 z" fill="#4b5563" />
          </marker>
          {#each flowNodes as node, idx (node.key)}
            <clipPath id={`flow-card-clip-${idx}`}>
              <rect
                x={node.x - node.width / 2 + 4}
                y="236"
                width={Math.max(0, node.width - 8)}
                height="90"
                rx="6"
              />
            </clipPath>
          {/each}
        </defs>

        <!-- Client -> Router downward Send link -->
        <path
          d="M 196 58 L 196 106"
          class={activeReq ? "flow-link send-live" : activeStageIndex >= 1 ? "flow-link send-done" : "flow-link idle"}
          marker-end={activeReq || activeStageIndex >= 1 ? "url(#arrow-send)" : "url(#arrow-dim)"}
        />
        <text x="188" y="84" text-anchor="end" class="flow-edge-label">
          {isPublicClient
            ? "/phase/public-pool"
            : isCircleClient
              ? "/phase/job-relay"
              : latestReq
                ? `/${latestReq.endpoint}`
                : "POST /api/chat"}
        </text>
        <text x="188" y="96" text-anchor="end" class="flow-edge-sub">
          {activeReq ? activeReq.phase : isRemoteClient ? "Noise" : "loopback"}
        </text>

        <!-- Router -> Client return Stream & Verify arc -->
        <path
          d="M 288 134 C 362 134, 362 34, 290 34"
          class={latestReq?.phase === "streaming"
            ? "flow-link rx-live"
            : latestReq?.phase === "done"
              ? "flow-link rx-ready"
              : "flow-link idle"}
          marker-end={latestReq?.phase === "streaming" || latestReq?.phase === "done"
            ? "url(#arrow-rx)"
            : "url(#arrow-dim)"}
        />
        <text x="355" y="79" text-anchor="middle" class="flow-edge-label rx-label">
          {latestReq && latestReq.tok_per_s > 0 ? `${latestReq.tok_per_s.toFixed(1)} t/s` : "stream"}
        </text>
        <text x="355" y="92" text-anchor="middle" class="flow-edge-sub">
          {latestVerified
            ? "verified"
            : latestReq?.phase === "done"
              ? "done"
              : latestReq?.phase === "streaming"
                ? `${latestReq.tokens} tok`
                : isRemoteClient
                  ? "Noise"
                  : "NDJSON"}
        </text>

        <!-- Fan-out & Return Connectors from Router to Compute Nodes -->
        {#each flowNodes as node (node.key)}
          {@const txOff = -6}
          {@const rxOff = 6}
          {@const nodeParticipating = node.isLocal
            ? localActive || localReady
            : (node.slices ?? 0) > 0 || node.activeTunnels > 0}
          <!-- Outbound link (Router -> GPU/Helper) -->
          <path
            d={`M ${210 + txOff} 170 C ${210 + txOff} 204, ${node.x + txOff} 198, ${node.x + txOff} 234`}
            class={linkStrokeClass(node, "tx")}
            marker-end={node.isLocal
              ? nodeParticipating
                ? "url(#arrow-send)"
                : "url(#arrow-dim)"
              : node.txRate > 0 || nodeParticipating
                ? "url(#arrow-tx)"
                : "url(#arrow-dim)"}
          />
          <!-- Inbound return link (GPU/Helper -> Router) -->
          <path
            d={`M ${node.x + rxOff} 234 C ${node.x + rxOff} 198, ${210 + rxOff} 204, ${210 + rxOff} 170`}
            class={linkStrokeClass(node, "rx")}
            marker-end={node.rxRate > 0 || nodeParticipating ? "url(#arrow-rx)" : "url(#arrow-dim)"}
          />
        {/each}

        <!-- Protocol trunk badge positioned over remote helper / circle links -->
        {#if isRemoteDelegated || helperCount > 0 || circlePeers.length > 0}
          <rect x="72" y="191" width="144" height="17" rx="8.5" class="flow-proto-pill" />
          <text x="144" y="203" text-anchor="middle" class="flow-proto-text">
            {isRemoteDelegated
              ? "Noise · /phase/job-relay"
              : helperCount > 0
                ? "Noise · /phase/shard-rpc"
                : "Noise · /phase/inference"}
          </text>
        {/if}

        <!-- Top Node: Local Client -->
        <g class="flow-node">
          <rect
            x="132"
            y="10"
            width="156"
            height="48"
            rx="9"
            class="flow-box"
            class:active-box={Boolean(activeReq)}
          />
          <circle
            cx="146"
            cy="25"
            r="4"
            class="flow-led"
            class:led-live={Boolean(activeReq)}
            class:led-ok={!activeReq && latestReq?.phase === "done"}
          />
          <text x="156" y="29" class="flow-node-title">
            {isPublicClient ? "Public Pool Client" : isCircleClient ? "Circle Client" : "Local Client"}
          </text>
          <text x="144" y="46" class="flow-node-sub">
            {latestReq
              ? `${isPublicClient ? "Public Pool" : isCircleClient ? "Circle" : "Chat"} · TTFT ${formatMs(latestReq.ttft_ms)}`
              : "LUCID Chat / Open WebUI"}
          </text>
        </g>

        <!-- Center Hub: LUCID Router & Coordinator -->
        <g class="flow-node">
          <rect
            x="104"
            y="108"
            width="212"
            height="62"
            rx="10"
            class="flow-box hub-box"
            class:active-box={Boolean(activeReq)}
          />
          <circle
            cx="119"
            cy="125"
            r="4.5"
            class="flow-led"
            class:led-live={Boolean(activeReq)}
            class:led-ok={!activeReq && latestReq?.phase === "done"}
            class:led-err={latestReq?.phase === "error"}
          />
          <text x="130" y="129" class="flow-node-title">LUCID Coordinator</text>
          <text x="304" y="129" text-anchor="end" class="flow-node-badge">
            {telemetry?.cluster.tensor_split ?? (telemetryQuorum ? telemetryQuorum.state : "100%")}
          </text>
          <text x="118" y="146" class="flow-node-mono">
            {truncateLabel(activeReq?.model ?? telemetry?.cluster.resident_models[0] ?? latestReq?.model ?? "No active model", 28)}
          </text>
          <text x="118" y="160" class="flow-node-sub" class:queued-fill={Boolean(queuedReq)}>
            {latestReq
              ? `${queuedReq ? queuedLabel(queuedReq) : hubStatusLabel(latestReq)} · ${formatMs(latestReq.total_ms ?? latestReq.elapsed_ms)}`
              : helperCount > 0
                ? `${helperCount + 1} GPUs configured · loopback`
                : circlePeers.length > 0
                  ? `${onlineCirclePeerCount} circle ${onlineCirclePeerCount === 1 ? "device" : "devices"} online`
                  : "1 GPU configured · loopback"}
          </text>
          {#if telemetryQuorum}
            {@const quorumX = queuedWaiting > 0 ? 166 : 230}
            <rect
              x={quorumX}
              y="100"
              width="82"
              height="15"
              rx="7.5"
              class="flow-quorum-pill"
              class:ready={telemetryQuorum.state === "ready"}
              class:loading={telemetryQuorum.state === "loading"}
              class:waiting={telemetryQuorum.state !== "ready" && telemetryQuorum.state !== "loading"}
            />
            <text
              x={quorumX + 41}
              y="111"
              text-anchor="middle"
              class="flow-quorum-text"
              class:ready={telemetryQuorum.state === "ready"}
              class:loading={telemetryQuorum.state === "loading"}
              class:waiting={telemetryQuorum.state !== "ready" && telemetryQuorum.state !== "loading"}
            >
              {quorumPillText(telemetryQuorum, true)}
            </text>
          {/if}
          {#if queuedWaiting > 0}
            <!-- Slot-queue badge straddling the hub's top-right corner -->
            <rect x="252" y="100" width="60" height="15" rx="7.5" class="flow-queue-pill" />
            <text x="282" y="111" text-anchor="middle" class="flow-queue-text">
              {queuedWaiting} waiting
            </text>
          {/if}
        </g>

        <!-- Bottom Compute Nodes: Helpers + Local GPU -->
        {#each flowNodes as node, idx (node.key)}
          {@const left = node.x - node.width / 2}
          {@const showRightBadge =
            node.width >= 106 && node.slices === null && node.slicePct !== null}
          {@const titleMaxChars = Math.max(
            6,
            Math.floor((node.width - (showRightBadge ? 74 : 26)) / 6.2),
          )}
          {@const subMaxChars = Math.max(8, Math.floor((node.width - 18) / 5.2))}
          {@const idleHelper = node.isLocal
            ? isRemoteDelegated || localExcluded
            : node.slices === 0 && node.activeTunnels === 0}
          <g class="flow-node" class:idle-helper-node={idleHelper}>
            <rect
              x={left}
              y="236"
              width={node.width}
              height="90"
              rx="9"
              class="flow-box"
              class:local-box={node.isLocal}
              class:helper-a-box={!node.isLocal && idx % 2 === 0}
              class:helper-b-box={!node.isLocal && idx % 2 === 1}
              class:offline-box={!node.isLocal && (node.path === "unknown" || node.path === "offline")}
            />
            <g clip-path={`url(#flow-card-clip-${idx})`}>
            <circle
              cx={left + 12}
              cy="252"
              r="3.8"
              class="flow-led"
              class:led-live={node.isLocal
                ? localActive && !localExcluded
                : node.isCirclePeer
                  ? Boolean(activeReq && activeReq.route === "peer" && node.online)
                  : node.txRate > 0 || node.rxRate > 0}
              class:led-ok={node.isLocal
                ? !localActive && localReady
                : node.isCirclePeer
                  ? Boolean(node.online && !(activeReq && activeReq.route === "peer"))
                  : node.activeTunnels > 0 && node.txRate === 0 && node.rxRate === 0}
              class:led-warn={!node.isLocal && node.path === "relayed"}
              class:led-off={(node.isLocal && localExcluded) || (!node.isLocal && node.activeTunnels === 0 && (node.path === "unknown" || node.path === "offline"))}
            />
            <text x={left + 21} y="256" class="flow-node-title">
              {truncateLabel(
                node.slices !== null && node.width >= 115
                  ? `${node.isLocal && node.width < 150 ? (localExcluded ? "Coord" : "Local") : node.label} · ${formatSliceCount(node.slices)}`
                  : node.isLocal && node.width < 120
                    ? localExcluded
                      ? "Coord"
                      : "Local"
                    : node.label,
                titleMaxChars,
              )}
            </text>
            {#if showRightBadge && node.slicePct !== null}
              <text x={left + node.width - 8} y="256" text-anchor="end" class="flow-node-pct">
                {node.slicePct}%
              </text>
            {/if}
            <text x={left + 10} y="274" class="flow-node-sub">
              {truncateLabel(node.pathText, subMaxChars)}
            </text>
            {#if node.isLocal}
              {#if localExcluded}
                <text x={left + 10} y="292" class="flow-node-mono">Excluded</text>
                <text x={left + 10} y="310" class="flow-node-sub">
                  {truncateLabel("Output head only", subMaxChars)}
                </text>
              {:else if isRemoteDelegated}
                <text x={left + 10} y="292" class="flow-node-mono">Standby</text>
                <text x={left + 10} y="310" class="flow-node-sub">
                  {truncateLabel("Delegated to home peer", subMaxChars)}
                </text>
              {:else}
                <text x={left + 10} y="292" class="flow-node-mono">
                  {currentTokS > 0 ? `${currentTokS.toFixed(1)} tok/s` : "Ready"}
                </text>
                <text x={left + 10} y="310" class="flow-node-sub">
                  {truncateLabel(
                    telemetry?.cluster.resident_models.length ? "Model resident" : "On-demand load",
                    subMaxChars,
                  )}
                </text>
              {/if}
            {:else if node.isCirclePeer}
              <text x={left + 10} y="292" class="flow-node-mono">
                {node.online
                  ? activeReq?.route === "peer"
                    ? currentTokS > 0
                      ? `${currentTokS.toFixed(1)} tok/s`
                      : "Streaming…"
                    : latestReq?.route === "peer" && latestReq.tok_per_s > 0
                      ? `${latestReq.tok_per_s.toFixed(1)} tok/s`
                      : "Circle ready"
                  : "Offline"}
              </text>
              <text x={left + 10} y="310" class="flow-node-sub">
                {truncateLabel(
                  node.online
                    ? isRemoteDelegated
                      ? "Coordinated at home"
                      : pathBadge(node.path)
                    : "Not connected",
                  subMaxChars,
                )}
              </text>
            {:else if node.hydration && node.hydration.state === "hydrating"}
              <text x={left + 10} y="292" class="flow-node-mono tx-fill">
                Hydrating {node.hydration.ready_tensors}/{node.hydration.total_tensors}
              </text>
              <text x={left + 10} y="305" class="flow-node-mono rx-fill">
                {node.hydration.bytes_per_sec > 0 ? formatRate(node.hydration.bytes_per_sec) : "Verifying…"}
              </text>
              <text x={left + 10} y="319" class="flow-node-sub">
                {formatBytes(node.hydration.ready_bytes, true)} / {formatBytes(node.hydration.total_bytes, true)}
              </text>
            {:else if node.slices === 0}
              <text x={left + 10} y="292" class="flow-node-mono">
                Standby
              </text>
              <text x={left + 10} y="310" class="flow-node-sub">
                {truncateLabel(node.online ? "Idle / offer pending" : "Offline", subMaxChars)}
              </text>
            {:else}
              <text x={left + 10} y="292" class="flow-node-mono tx-fill">
                ↑ {formatRate(node.txRate)}
              </text>
              <text x={left + 10} y="305" class="flow-node-mono rx-fill">
                ↓ {formatRate(node.rxRate)}
              </text>
              <text x={left + 10} y="319" class="flow-node-sub">
                {#if node.dedupSavedBytes > 0}
                  Dedup {formatBytes(node.dedupSavedBytes, true)} · ↑{formatBytes(node.txTotal, true)}
                {:else}
                  Σ ↑{formatBytes(node.txTotal, true)} ↓{formatBytes(node.rxTotal, true)}
                {/if}
              </text>
            {/if}
            </g>
          </g>
        {/each}
      </svg>
      </div>

      <!-- Compact connector legend -->
      <div class="flow-legend">
        <span><i class="leg-swatch tx"></i>Outbound TX</span>
        <span><i class="leg-swatch rx"></i>Return RX / Stream</span>
        <span><i class="leg-swatch relayed"></i>Relayed</span>
        <span><i class="leg-swatch local"></i>Local GPU</span>
      </div>
    </section>
  {:else}
  <!-- Live Round-Trip Stage Flow -->
  <section class="panel">
    <div class="panel-head">
      <span class="panel-label">Round-Trip Flow</span>
      {#if latestReq}
        <span class="pill" class:sharded={latestReq.route === "trusted-circle-sharded"}>
          {routeBadge(latestReq.route, activeHelperCount)}
        </span>
      {:else}
        <span class="pill idle">Idle · Waiting for chat</span>
      {/if}
    </div>

    <div class="stage-strip" role="status" aria-label="Round trip progress">
      {#each STAGES as stage, idx}
        <div
          class="stage"
          class:reached={activeStageIndex >= idx}
          class:current={Boolean(activeReq) && activeStageIndex === idx}
        >
          <span class="stage-dot"></span>
          <span class="stage-name">{stage.label}</span>
        </div>
        {#if idx < STAGES.length - 1}
          <div class="stage-link" class:lit={activeStageIndex > idx}></div>
        {/if}
      {/each}
    </div>

    {#if latestReq}
      <div class="kpi-row">
        <div class="kpi">
          <span class="kpi-label">Model</span>
          <span class="kpi-val mono truncate" title={latestReq.model}>{latestReq.model}</span>
        </div>
        <div class="kpi">
          <span class="kpi-label">TTFT</span>
          <span class="kpi-val mono">{formatMs(latestReq.ttft_ms)}</span>
        </div>
        <div class="kpi">
          <span class="kpi-label">Speed</span>
          <span class="kpi-val mono accent">
            {latestReq.tok_per_s > 0 ? `${latestReq.tok_per_s.toFixed(1)} t/s` : "—"}
          </span>
        </div>
        <div class="kpi">
          <span class="kpi-label">Total</span>
          <span class="kpi-val mono">{formatMs(latestReq.total_ms ?? latestReq.elapsed_ms)}</span>
        </div>
      </div>
    {/if}

    {#if queue}
      <div
        class="queue-line mono"
        class:waiting={queue.queued > 0}
        title={`Waiting queue holds up to ${queue.max_queue_depth}`}
      >
        Queue: {queue.queued} waiting · {queue.active_slots}/{queue.max_slots} slots
      </div>
    {/if}
  </section>

  <!-- Activity Monitor Sparkline: Token Throughput -->
  <section class="panel">
    <div class="panel-head">
      <span class="panel-label">Inference Throughput</span>
      <span class="mono metric-right">
        <strong class="accent">{currentTokS.toFixed(1)} tok/s</strong>
        <span class="dim">· peak {peakTokS.toFixed(1)}</span>
      </span>
    </div>
    <svg class="spark" viewBox={`0 0 ${HISTORY_LEN * 6} 46`} preserveAspectRatio="none">
      <line x1="0" y1="23" x2={HISTORY_LEN * 6} y2="23" class="grid-line" />
      {#each tokHistory as val, i}
        {@const h = Math.max(val > 0 ? 2 : 0, (val / peakTokS) * 42)}
        <rect
          x={i * 6 + 1}
          y={45 - h}
          width="4"
          height={h}
          rx="1"
          class="bar-tok"
        />
      {/each}
    </svg>
  </section>

  <!-- GPU Slice Topology & Encrypted Tunnel I/O -->
  <section class="panel">
    <div class="panel-head">
      <div class="panel-head-group">
        <span class="panel-label">
          GPU Distribution
          {#if telemetry?.cluster.active_rpc_offload}
            · {helperCount + 1} GPUs
          {:else if circlePeers.length > 0}
            · Trusted Circle ({onlineCirclePeerCount} online)
          {:else}
            · Single GPU
          {/if}
        </span>
        {#if telemetryQuorum}
          <span
            class="pill quorum-pill"
            class:ready={telemetryQuorum.state === "ready"}
            class:loading={telemetryQuorum.state === "loading"}
            class:waiting={telemetryQuorum.state !== "ready" && telemetryQuorum.state !== "loading"}
          >
            {quorumPillText(telemetryQuorum)}
          </span>
        {/if}
      </div>
      <span class="mono metric-right dim">
        {totalHelperRate > 0 ? formatRate(totalHelperRate) : (telemetry?.cluster.tensor_split ?? "100% local")}
      </span>
    </div>

    <!-- Proportional slice bar -->
    <div class="slice-bar" aria-label="GPU layer distribution">
      {#each helperSeries as helper, idx}
        {@const slices = localSlices === null ? null : helper.slices}
        {@const w =
          slices !== null
            ? Math.max(slices, 0.5)
            : Math.max(helper.slicePct ?? 100 / (helperSeries.length + 1), 6)}
        <div
          class="slice-seg"
          class:helper-a={idx % 2 === 0}
          class:helper-b={idx % 2 === 1}
          style={`flex-grow: ${w};`}
          title={`${helper.label}: ${slices !== null ? formatSliceCount(slices) : helper.slicePct !== null ? `${helper.slicePct}%` : "auto"} (${pathBadge(helper.path)})`}
        >
          {#if slices !== null}
            <span>{helper.label} · {formatSliceCount(slices)}</span>
          {:else}
            <span>{helper.label}</span>
            {#if helper.slicePct !== null}<span class="mono">{helper.slicePct}%</span>{/if}
          {/if}
        </div>
      {/each}
      {#if !localExcluded}
        <div
          class="slice-seg local"
          style={`flex-grow: ${localSlices !== null ? Math.max(localSlices, 0.5) : Math.max(localPct ?? 80, 12)};`}
          title={`This Device (${localBackend}): ${localSlices !== null ? formatSliceCount(localSlices) : localPct !== null ? `${localPct}%` : "auto"}`}
        >
          <span>This Device · {localBackend}</span>
          {#if localSlices !== null}
            <span class="mono">{formatSliceCount(localSlices)}</span>
          {:else if localPct !== null}
            <span class="mono">{localPct}%</span>
          {/if}
        </div>
      {/if}
    </div>

    <!-- Per-helper Activity Monitor I/O graphs -->
    {#if helperSeries.length > 0}
      <div class="helper-grid">
        {#each helperSeries as helper, idx}
          {@const maxRate = Math.max(4096, ...helper.txHistory, ...helper.rxHistory)}
          <div class="helper-card">
            <div class="helper-top">
              <div class="helper-id">
                <span
                  class="mini-dot"
                  class:connected={helper.activeTunnels > 0}
                  class:a={idx % 2 === 0}
                  class:b={idx % 2 === 1}
                ></span>
                <strong>
                  {helper.slices !== null
                    ? `${helper.label} · ${formatSliceCount(helper.slices)}`
                    : helper.label}
                </strong>
                {#if formatBackendName(helper.backend)}
                  <span class="mono dim">{formatBackendName(helper.backend)}</span>
                {/if}
                {#if formatLayersShort(helper.layers, totalLayers)}
                  <span class="mono dim">{formatLayersShort(helper.layers, totalLayers)}</span>
                {:else if helper.slices === null && helper.slicePct !== null}
                  <span class="mono dim">{helper.slicePct}%</span>
                {/if}
                <span class="dim">{pathBadge(helper.path)}</span>
              </div>
              <span class="mono helper-rates">
                <span class="tx">↑ {formatRate(helper.txRate)}</span>
                <span class="rx">↓ {formatRate(helper.rxRate)}</span>
              </span>
            </div>
            <svg class="spark mini" viewBox={`0 0 ${HISTORY_LEN * 6} 28`} preserveAspectRatio="none">
              {#each helper.txHistory as txv, i}
                {@const rxv = helper.rxHistory[i] ?? 0}
                {@const txH = Math.max(txv > 0 ? 1.5 : 0, (txv / maxRate) * 13)}
                {@const rxH = Math.max(rxv > 0 ? 1.5 : 0, (rxv / maxRate) * 13)}
                <rect x={i * 6 + 1} y={14 - txH} width="4" height={txH} rx="0.8" class="bar-tx" />
                <rect x={i * 6 + 1} y={14} width="4" height={rxH} rx="0.8" class="bar-rx" />
              {/each}
              <line x1="0" y1="14" x2={HISTORY_LEN * 6} y2="14" class="grid-line" />
            </svg>
            <div class="helper-foot mono dim">
              <span>Noise /shard-rpc</span>
              <span>Session ↑{formatBytes(helper.txTotal, true)} ↓{formatBytes(helper.rxTotal, true)}</span>
            </div>
          </div>
        {/each}
      </div>
    {:else if circlePeers.length > 0}
      <div class="helper-grid">
        {#each circlePeers as peer, idx}
          <div class="helper-card">
            <div class="helper-top">
              <div class="helper-id">
                <span
                  class="mini-dot"
                  class:connected={peer.online}
                  class:a={idx % 2 === 0}
                  class:b={idx % 2 === 1}
                ></span>
                <strong>{peer.label}</strong>
                <span class="dim">{peer.online ? pathBadge(peer.path) : "Offline"}</span>
              </div>
              <span class="mono dim">{peer.online ? "Trusted Circle" : "Offline"}</span>
            </div>
            <div class="helper-foot mono dim">
              <span>Noise /phase/inference</span>
              <span>{peer.online ? "Ready for remote chat" : "Waiting for peer"}</span>
            </div>
          </div>
        {/each}
      </div>
    {:else}
      <p class="dim empty-note">
        Running on this device ({localBackend}). Enable GPU helpers in Cluster to monitor live
        multi-device activation traffic.
      </p>
    {/if}
  </section>
  {/if}

  <!-- Recent Round-Trips (Metadata Only) -->
  <section class="panel" data-tauri-drag-region="false">
    <div class="panel-head rt-head">
      <div class="rt-head-left">
        <span class="panel-label">Recent Round-Trips</span>
        {#if telemetry && telemetry.cluster.resident_models.length > 0}
          <span class="dim mono truncate rt-loaded">Loaded: {telemetry.cluster.resident_models.join(", ")}</span>
        {/if}
      </div>
      <div class="rt-controls">
        <div class="rt-seg" role="group" aria-label="Time window">
          {#each TIME_RANGES as r (r.key)}
            <button
              type="button"
              class="rt-seg-btn"
              class:active={rtRange === r.key}
              onclick={() => {
                rtRange = r.key;
                hoveredPoint = null;
                hoveredBucket = null;
              }}
            >
              {r.label}
            </button>
          {/each}
        </div>
        <div class="rt-seg" role="group" aria-label="Chart metric">
          {#each CHART_METRICS as m (m.key)}
            <button
              type="button"
              class="rt-seg-btn"
              class:active={rtMetric === m.key}
              onclick={() => {
                rtMetric = m.key;
                hoveredPoint = null;
                hoveredBucket = null;
              }}
            >
              {m.label}
            </button>
          {/each}
        </div>
      </div>
    </div>

    <!-- Caller Breakdown & Window Stats -->
    <div class="rt-meta-bar">
      <div class="rt-caller-filters" role="group" aria-label="Filter by caller">
        <button
          type="button"
          class="rt-filter-pill"
          class:active={rtCallerFilter === "all"}
          onclick={() => (rtCallerFilter = "all")}
        >
          All <span class="mono">{rtChart.counts.all}</span>
        </button>
        <button
          type="button"
          class="rt-filter-pill caller-public"
          class:active={rtCallerFilter === "public"}
          onclick={() => (rtCallerFilter = rtCallerFilter === "public" ? "all" : "public")}
        >
          <span class="rt-dot dot-public" aria-hidden="true"></span>
          Public <span class="mono">{rtChart.counts.public}</span>
        </button>
        <button
          type="button"
          class="rt-filter-pill caller-circle"
          class:active={rtCallerFilter === "circle"}
          onclick={() => (rtCallerFilter = rtCallerFilter === "circle" ? "all" : "circle")}
        >
          <span class="rt-dot dot-circle" aria-hidden="true"></span>
          Circle <span class="mono">{rtChart.counts.circle}</span>
        </button>
        <button
          type="button"
          class="rt-filter-pill caller-local"
          class:active={rtCallerFilter === "local"}
          onclick={() => (rtCallerFilter = rtCallerFilter === "local" ? "all" : "local")}
        >
          <span class="rt-dot dot-local" aria-hidden="true"></span>
          Local <span class="mono">{rtChart.counts.local}</span>
        </button>
      </div>
      <div class="rt-stats mono">
        {#if rtChart.summary.avgTokS !== null}
          <span>avg <strong>{rtChart.summary.avgTokS.toFixed(1)}</strong> t/s</span>
        {/if}
        {#if rtChart.summary.p50TtftMs !== null}
          <span>p50 TTFT <strong>{formatMs(rtChart.summary.p50TtftMs)}</strong></span>
        {/if}
        {#if rtChart.summary.p95TtftMs !== null && rtChart.summary.total >= 3}
          <span>p95 <strong>{formatMs(rtChart.summary.p95TtftMs)}</strong></span>
        {/if}
      </div>
    </div>

    <!-- Time-Series Chart -->
    <div class="rt-chart-wrap">
      <div bind:clientWidth={rtChartWidth}>
      <svg
        viewBox={`0 0 ${rtSvgW} ${RT_SVG_H}`}
        class="rt-chart-svg"
        role="img"
        aria-label={`Round-trip ${rtMetric} over ${rtChart.range.label}`}
        onmouseleave={() => {
          hoveredPoint = null;
          hoveredBucket = null;
        }}
      >
        <defs>
          <linearGradient id="rt-area-grad" x1="0" y1="0" x2="0" y2="1">
            <stop offset="0%" stop-color="#ef4444" stop-opacity="0.28" />
            <stop offset="100%" stop-color="#ef4444" stop-opacity="0.02" />
          </linearGradient>
        </defs>

        <!-- Horizontal grid lines + Y axis ticks -->
        {#each [0, 0.5, 1] as frac (frac)}
          {@const y = RT_PAD_T + RT_PLOT_H * (1 - frac)}
          <line
            x1={RT_PAD_L}
            y1={y}
            x2={rtSvgW - RT_PAD_R}
            y2={y}
            class="rt-grid-line"
          />
          <text x={RT_PAD_L - 6} y={y + 3} text-anchor="end" class="rt-axis-text">
            {formatChartAxisValue(rtChart.maxY * frac, rtMetric)}
          </text>
        {/each}

        <!-- X axis time ticks -->
        <text x={RT_PAD_L} y={RT_SVG_H - 5} text-anchor="start" class="rt-axis-text">
          {formatClockTick(rtChart.windowStartMs, rtRange)}
        </text>
        <text
          x={RT_PAD_L + rtPlotW / 2}
          y={RT_SVG_H - 5}
          text-anchor="middle"
          class="rt-axis-text"
        >
          {formatClockTick((rtChart.windowStartMs + rtChart.windowEndMs) / 2, rtRange)}
        </text>
        <text x={rtSvgW - RT_PAD_R} y={RT_SVG_H - 5} text-anchor="end" class="rt-axis-text">
          Now
        </text>

        {#if rtMetric === "activity"}
          <!-- Stacked Activity Bars by Caller (Public Pool / Circle / Local) -->
          {@const slotW = rtPlotW / rtChart.buckets.length}
          {@const barW = Math.max(4, slotW - 4)}
          {#each rtChart.buckets as b (b.index)}
            {@const x = RT_PAD_L + b.index * slotW + (slotW - barW) / 2}
            {@const baseY = RT_PAD_T + RT_PLOT_H}
            {@const pubH = (b.publicCount / rtChart.maxY) * RT_PLOT_H}
            {@const cirH = (b.circleCount / rtChart.maxY) * RT_PLOT_H}
            {@const locH = (b.localCount / rtChart.maxY) * RT_PLOT_H}
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <g
              class="rt-bar-group"
              onmouseenter={() => {
                hoveredBucket = b.totalCount > 0 ? b : null;
                hoveredPoint = null;
              }}
            >
              <rect
                x={RT_PAD_L + b.index * slotW}
                y={RT_PAD_T}
                width={slotW}
                height={RT_PLOT_H}
                fill="transparent"
              />
              {#if b.localCount > 0}
                <rect
                  {x}
                  y={baseY - locH}
                  width={barW}
                  height={Math.max(2, locH)}
                  rx="2"
                  class="rt-bar-local"
                />
              {/if}
              {#if b.circleCount > 0}
                <rect
                  {x}
                  y={baseY - locH - cirH}
                  width={barW}
                  height={Math.max(2, cirH)}
                  rx="2"
                  class="rt-bar-circle"
                />
              {/if}
              {#if b.publicCount > 0}
                <rect
                  {x}
                  y={baseY - locH - cirH - pubH}
                  width={barW}
                  height={Math.max(2, pubH)}
                  rx="2"
                  class="rt-bar-public"
                />
              {/if}
            </g>
          {/each}
        {:else}
          <!-- Line + Area + Caller-colored Points (tok/s, TTFT, Total) -->
          {#if rtAreaPath}
            <path d={rtAreaPath} fill="url(#rt-area-grad)" />
          {/if}
          {#if rtLinePoints}
            <polyline points={rtLinePoints} fill="none" class="rt-series-line" />
          {/if}
          {#each rtChart.points as pt (pt.id)}
            {@const cx = RT_PAD_L + pt.xFrac * rtPlotW}
            {@const cy = rtY(pt.value, rtChart.maxY)}
            <!-- svelte-ignore a11y_no_static_element_interactions -->
            <g
              onmouseenter={() => {
                hoveredPoint = pt;
                hoveredBucket = null;
              }}
            >
              <circle {cx} {cy} r="9" fill="transparent" />
              {#if pt.isLive}
                <circle {cx} {cy} r="6.5" class="rt-pt-pulse" />
              {/if}
              <circle
                {cx}
                {cy}
                r={hoveredPoint?.id === pt.id ? 4.5 : 3.2}
                class={`rt-pt rt-pt-${pt.caller}`}
              />
            </g>
          {/each}
        {/if}
      </svg>
      </div>

      {#if hoveredPoint}
        {@const req = hoveredPoint.req}
        <div class="rt-hover-strip mono">
          <span class={`rt-caller-tag tag-${hoveredPoint.caller}`}>{callerLabel(hoveredPoint.caller)}</span>
          <span class="truncate">{req.model}</span>
          <span>{formatClockTick(hoveredPoint.timestampMs, rtRange)}</span>
          <span>TTFT {formatMs(req.ttft_ms)}</span>
          <span class="accent">{req.tok_per_s > 0 ? `${req.tok_per_s.toFixed(1)} t/s` : "—"}</span>
          <span>{req.tokens}t · {formatMs(req.total_ms ?? req.elapsed_ms)}</span>
        </div>
      {:else if hoveredBucket}
        <div class="rt-hover-strip mono">
          <span>
            {formatClockTick(hoveredBucket.startMs, rtRange)}–{formatClockTick(hoveredBucket.endMs, rtRange)}
          </span>
          <strong>{hoveredBucket.totalCount} {hoveredBucket.totalCount === 1 ? "request" : "requests"}</strong>
          {#if hoveredBucket.publicCount > 0}
            <span class="rt-caller-tag tag-public">Public {hoveredBucket.publicCount}</span>
          {/if}
          {#if hoveredBucket.circleCount > 0}
            <span class="rt-caller-tag tag-circle">Circle {hoveredBucket.circleCount}</span>
          {/if}
          {#if hoveredBucket.localCount > 0}
            <span class="rt-caller-tag tag-local">Local {hoveredBucket.localCount}</span>
          {/if}
        </div>
      {:else}
        <div class="rt-hover-strip dim">
          {describeWindow(rtChart.summary.total, rtChart.range, rtCallerFilter)}
        </div>
      {/if}
    </div>

    {#if !telemetry || (telemetry.active_requests.length === 0 && telemetry.recent_requests.length === 0)}
      <p class="dim empty-note">
        Send a message from LUCID Chat or share your GPU with your Circle / Public Pool to watch live
        traffic and timing here.
      </p>
    {:else if rtChart.filteredRequests.length > 0}
      <div class="rt-list">
        {#each rtChart.filteredRequests.slice(0, 8) as req (req.id)}
          {@const caller = classifyRequestCaller(req)}
          {@const rowCancellable =
            req.total_ms === null &&
            (req.endpoint === "activate" ||
              req.phase === "loading" ||
              req.phase === "hydrating")}
          <div class="rt-row" class:live={req.total_ms === null}>
            <span class="rt-model mono truncate" title={`${req.model} (${req.endpoint})`}>
              {req.model}
            </span>
            <span class={`rt-route rt-caller-tag tag-${caller}`}>
              {formatRequestRouteBadge(req, activeHelperCount)}
            </span>
            <span class="rt-num mono" title="Time to first token">{formatMs(req.ttft_ms)}</span>
            <span class="rt-num mono accent" title="Tokens per second">
              {req.tok_per_s > 0 ? `${req.tok_per_s.toFixed(1)}` : "—"}
            </span>
            <span class="rt-num mono" title="Tokens">{req.tokens}t</span>
            <span class="rt-num mono" title="Total time">{formatMs(req.total_ms ?? req.elapsed_ms)}</span>
            <span
              class="rt-state"
              class:ok={req.phase === "done"}
              class:live={req.total_ms === null}
              class:err={req.phase === "error"}
            >
              {#if rowCancellable}
                <button
                  type="button"
                  class="rt-cancel-btn"
                  onclick={cancelActiveLoad}
                  disabled={cancellingLoad}
                  title="Cancel this in-flight load"
                >
                  {cancellingLoad ? "…" : "Cancel"}
                </button>
              {:else if req.total_ms === null}
                {req.phase}
              {:else if req.phase === "error"}
                {req.done_reason === "cancelled" ? "cancel" : "err"}
              {:else if req.done_reason === "length"}
                max
              {:else}
                ok
              {/if}
            </span>
          </div>
        {/each}
      </div>
    {/if}
  </section>
</div>
</div>

<style>
  .image-activity-card { display:flex; flex-direction:column; gap:.35rem; padding:.65rem; border:1px solid currentColor; border-radius:8px; font-size:.75rem; margin:.5rem; }
  :global(html, body) {
    margin: 0;
    padding: 0;
    background: var(--hud-bg);
    color: var(--hud-text);
    font-family: -apple-system, BlinkMacSystemFont, "SF Pro Text", "Inter", sans-serif;
  }

  /* Scrolls as one, because the page itself never scrolls. Sizes below follow
     the monitor's own width, as a window or as a panel. */
  .hud-root {
    container: monitor / inline-size;
    height: 100%;
    overflow-y: auto;
    overscroll-behavior: contain;
    background: var(--hud-bg);
  }

  .hud {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 0 12px 12px;
    min-height: 100%;
    box-sizing: border-box;
    background: var(--hud-bg);
    color: var(--hud-text);
    font-size: 12px;
  }

  .hud-header {
    position: sticky;
    top: 0;
    z-index: 2;
    display: grid;
    grid-template-columns: 1fr auto 1fr;
    align-items: center;
    gap: 8px;
    min-height: 28px;
    padding: 4px 2px;
    background: var(--hud-bg);
    user-select: none;
    -webkit-user-select: none;
  }

  .docked .hud-header {
    grid-template-columns: auto 1fr;
    padding: 8px 2px;
  }

  .docked .header-lead {
    display: none;
  }

  .header-lead {
    min-width: 68px;
    min-height: 24px;
    align-self: stretch;
  }

  .header-trail {
    display: flex;
    align-items: center;
    justify-content: flex-end;
    gap: 6px;
    min-width: 56px;
    min-height: 24px;
  }

  .pin-btn {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    padding: 2px 7px;
    border-radius: 999px;
    border: 1px solid var(--hud-pill-border);
    background: var(--hud-pill-bg);
    color: var(--hud-text-muted);
    font-size: 10px;
    font-weight: 600;
    cursor: pointer;
    transition: background 0.14s ease, border-color 0.14s ease, color 0.14s ease;
    white-space: nowrap;
  }

  .pin-btn:hover {
    color: var(--hud-text);
    border-color: var(--hud-text-muted);
  }

  .pin-btn.active {
    background: rgba(56, 189, 248, 0.16);
    border-color: rgba(56, 189, 248, 0.45);
    color: var(--hud-accent-text);
  }

  .privacy-tag {
    font-size: 10px;
    font-weight: 500;
    color: var(--hud-text-muted);
    background: var(--hud-pill-bg);
    border: 1px solid var(--hud-pill-border);
    padding: 2px 8px;
    border-radius: 999px;
    white-space: nowrap;
  }

  .view-toggle {
    justify-self: center;
    display: inline-flex;
    align-items: center;
    background: var(--hud-toggle-bg);
    border: 1px solid var(--hud-toggle-border);
    border-radius: 7px;
    padding: 2px;
    gap: 2px;
  }

  .toggle-btn {
    background: transparent;
    border: none;
    color: var(--hud-text-muted);
    font-size: 11px;
    font-weight: 500;
    padding: 3px 13px;
    border-radius: 5.5px;
    cursor: pointer;
    line-height: 1.25;
    transition: background 120ms ease, color 120ms ease, box-shadow 120ms ease;
  }

  .toggle-btn:hover:not(.active) {
    color: var(--hud-text);
  }

  .toggle-btn.active {
    background: var(--hud-toggle-active-bg);
    color: var(--hud-toggle-active-text);
    font-weight: 600;
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.12), 0 0 0 0.5px var(--hud-toggle-border);
  }

  .flow-panel {
    gap: 6px;
  }

  .flow-zoom-btn {
    display: inline-flex;
    align-items: center;
    justify-content: center;
    width: 24px;
    height: 22px;
    padding: 0;
    border: 1px solid var(--hud-pill-border);
    background: var(--hud-pill-bg);
    color: var(--hud-text-muted);
    border-radius: 999px;
    cursor: pointer;
    flex-shrink: 0;
  }

  .flow-zoom-btn:hover,
  .flow-zoom-btn.active {
    color: var(--hud-text);
    border-color: var(--hud-text-muted);
  }

  .flow-stage {
    width: 100%;
    background: var(--hud-canvas-bg);
    border: 1px solid var(--hud-canvas-border);
    border-radius: 8px;
    display: flex;
    justify-content: center;
    overflow: hidden;
  }

  .flow-svg {
    width: 100%;
    max-width: 460px;
    height: auto;
    display: block;
  }

  .flow-svg.fit {
    max-width: none;
  }

  .flow-box {
    fill: var(--hud-box-bg);
    stroke: var(--hud-box-stroke);
    stroke-width: 1.2;
  }

  .flow-box.hub-box {
    fill: var(--hud-hub-bg);
    stroke: var(--hud-hub-stroke);
  }

  .flow-box.active-box {
    stroke: rgba(255, 107, 99, 0.75);
  }

  .flow-box.local-box {
    stroke: rgba(239, 68, 68, 0.52);
  }

  .flow-box.helper-a-box {
    stroke: rgba(14, 165, 233, 0.55);
  }

  .flow-box.helper-b-box {
    stroke: rgba(16, 185, 129, 0.55);
  }

  .flow-box.offline-box {
    stroke: var(--hud-link-offline);
    stroke-dasharray: 4 3;
    opacity: 0.72;
  }

  .flow-led {
    fill: var(--hud-dot-border);
  }

  .flow-led.led-live {
    fill: #ff3b30;
  }

  .flow-led.led-ok {
    fill: #10b981;
  }

  .flow-led.led-warn {
    fill: #f59e0b;
  }

  .flow-led.led-err {
    fill: #f59e0b;
  }

  .flow-led.led-off {
    fill: var(--hud-dot-border);
  }

  .flow-node-title {
    fill: var(--hud-text-strong);
    font-size: 10.5px;
    font-weight: 600;
  }

  .flow-node-pct {
    fill: var(--hud-text-strong);
    font-size: 10px;
    font-weight: 700;
    font-family: ui-monospace, "SF Mono", Menlo, monospace;
  }

  .flow-node-badge {
    fill: var(--hud-text-muted);
    font-size: 9.5px;
    font-family: ui-monospace, "SF Mono", Menlo, monospace;
  }

  .flow-node-mono {
    fill: var(--hud-text);
    font-size: 9.5px;
    font-family: ui-monospace, "SF Mono", Menlo, monospace;
  }

  .flow-node-mono.tx-fill {
    fill: var(--hud-tx-text);
  }

  .flow-node-mono.rx-fill {
    fill: var(--hud-rx-text);
  }

  .flow-node-sub.queued-fill {
    fill: var(--hud-warn-text);
  }

  .flow-queue-pill {
    fill: var(--hud-quorum-wait-bg);
    stroke: rgba(245, 158, 11, 0.65);
    stroke-width: 1;
  }

  .flow-queue-text {
    fill: var(--hud-quorum-wait-text);
    font-size: 8.5px;
    font-weight: 700;
  }

  .flow-quorum-pill {
    fill: var(--hud-pill-bg);
    stroke: var(--hud-hub-stroke);
    stroke-width: 1;
  }

  .flow-quorum-pill.ready {
    fill: var(--hud-quorum-ready-bg);
    stroke: rgba(16, 185, 129, 0.65);
  }

  .flow-quorum-pill.waiting {
    fill: var(--hud-quorum-wait-bg);
    stroke: rgba(245, 158, 11, 0.65);
  }

  .flow-quorum-pill.loading {
    fill: var(--hud-quorum-load-bg);
    stroke: rgba(14, 165, 233, 0.65);
  }

  .flow-quorum-text {
    fill: var(--hud-pill-text);
    font-size: 8.5px;
    font-weight: 700;
    font-family: ui-monospace, "SF Mono", Menlo, monospace;
  }

  .flow-quorum-text.ready {
    fill: var(--hud-quorum-ready-text);
  }

  .flow-quorum-text.waiting {
    fill: var(--hud-quorum-wait-text);
  }

  .flow-quorum-text.loading {
    fill: var(--hud-quorum-load-text);
  }

  .flow-node-sub {
    fill: var(--hud-text-dim);
    font-size: 9px;
  }

  .idle-helper-node {
    opacity: 0.48;
  }

  .flow-edge-label {
    fill: var(--hud-text);
    font-size: 9px;
    font-family: ui-monospace, "SF Mono", Menlo, monospace;
  }

  .flow-edge-label.rx-label {
    fill: var(--hud-rx-text);
  }

  .flow-edge-sub {
    fill: var(--hud-text-dim);
    font-size: 8.5px;
  }

  .flow-proto-pill {
    fill: var(--hud-box-bg);
    stroke: var(--hud-box-stroke);
    stroke-width: 1;
  }

  .flow-proto-text {
    fill: var(--hud-text-muted);
    font-size: 8.5px;
    font-family: ui-monospace, "SF Mono", Menlo, monospace;
  }

  .flow-link {
    fill: none;
    stroke: var(--hud-link-idle);
    stroke-width: 1.5;
  }

  .flow-link.send-done {
    stroke: rgba(239, 68, 68, 0.55);
    stroke-width: 1.8;
  }

  .flow-link.send-live,
  .flow-link.local-live {
    stroke: #ef4444;
    stroke-width: 2.2;
    stroke-dasharray: 6 4;
    animation: flow-dash 0.7s linear infinite;
  }

  .flow-link.local-idle {
    stroke: rgba(239, 68, 68, 0.35);
    stroke-width: 1.5;
  }

  .flow-link.local-ready {
    stroke: rgba(239, 68, 68, 0.72);
    stroke-width: 1.7;
  }

  .flow-link.tx-ready {
    stroke: rgba(14, 165, 233, 0.48);
    stroke-width: 1.6;
  }

  .flow-link.tx-live {
    stroke: #0ea5e9;
    stroke-width: 2.2;
    stroke-dasharray: 6 4;
    animation: flow-dash 0.65s linear infinite;
  }

  .flow-link.rx-ready {
    stroke: rgba(16, 185, 129, 0.52);
    stroke-width: 1.6;
  }

  .flow-link.rx-live {
    stroke: #10b981;
    stroke-width: 2.2;
    stroke-dasharray: 6 4;
    animation: flow-dash 0.65s linear infinite;
  }

  .flow-link.relayed {
    stroke: rgba(245, 158, 11, 0.55);
    stroke-dasharray: 4 3;
    stroke-width: 1.5;
  }

  .flow-link.relayed-live {
    stroke: #f59e0b;
    stroke-width: 2.2;
    stroke-dasharray: 5 4;
    animation: flow-dash 0.85s linear infinite;
  }

  .flow-link.offline {
    stroke: var(--hud-link-offline);
    stroke-dasharray: 3 4;
    stroke-width: 1.2;
  }

  @keyframes flow-dash {
    to {
      stroke-dashoffset: -20;
    }
  }

  @media (prefers-reduced-motion: reduce) {
    .flow-link {
      animation: none !important;
    }
  }

  .flow-legend {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    font-size: 9.5px;
    color: var(--hud-text-dim);
    padding: 0 2px;
  }

  .flow-legend span {
    display: inline-flex;
    align-items: center;
    gap: 5px;
  }

  .leg-swatch {
    width: 12px;
    height: 2.5px;
    border-radius: 2px;
    display: inline-block;
  }

  .leg-swatch.tx {
    background: #0ea5e9;
  }

  .leg-swatch.rx {
    background: #10b981;
  }

  .leg-swatch.relayed {
    background: #f59e0b;
  }

  .leg-swatch.local {
    background: #ef4444;
  }

  .hud-error {
    background: var(--hud-err-bg);
    border: 1px solid var(--hud-err-border);
    color: var(--hud-err-text);
    padding: 6px 8px;
    border-radius: 8px;
    font-size: 11px;
  }

  .panel {
    background: var(--hud-panel-bg);
    border: 1px solid var(--hud-panel-border);
    border-radius: 10px;
    padding: 10px;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .panel-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
  }

  .panel-head-group {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
    min-width: 0;
  }

  .panel-label {
    font-size: 11px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.05em;
    color: var(--hud-text-muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }

  .pill {
    display: inline-flex;
    align-items: center;
    height: 22px;
    font-size: 10px;
    font-weight: 500;
    padding: 0 8px;
    border-radius: 999px;
    background: var(--hud-pill-bg);
    color: var(--hud-pill-text);
    border: 1px solid var(--hud-pill-border);
    white-space: nowrap;
    flex-shrink: 0;
  }

  .pill.sharded,
  .pill.quorum-pill.ready {
    background: rgba(16, 185, 129, 0.14);
    border-color: rgba(16, 185, 129, 0.4);
    color: var(--hud-quorum-ready-text);
  }

  .pill.quorum-pill.waiting {
    background: rgba(245, 158, 11, 0.14);
    border-color: rgba(245, 158, 11, 0.45);
    color: var(--hud-quorum-wait-text);
  }

  .pill.quorum-pill.loading {
    background: rgba(14, 165, 233, 0.14);
    border-color: rgba(14, 165, 233, 0.45);
    color: var(--hud-quorum-load-text);
  }

  .pill.idle {
    color: var(--hud-text-dim);
  }

  .stage-strip {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 4px;
    padding: 4px 2px;
  }

  .stage {
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 4px;
    color: var(--hud-text-dim);
    font-size: 10px;
  }

  .stage.reached {
    color: var(--hud-text-strong);
  }

  .stage-dot {
    width: 9px;
    height: 9px;
    border-radius: 999px;
    background: var(--hud-dot-idle);
    border: 1px solid var(--hud-dot-border);
  }

  .stage.reached .stage-dot {
    background: #10b981;
    border-color: #34d399;
  }

  .stage.current .stage-dot {
    background: #ff2d20;
    border-color: #ff857d;
    box-shadow: 0 0 8px rgba(255, 45, 32, 0.9);
  }

  .stage-link {
    flex: 1;
    height: 2px;
    background: var(--hud-dot-idle);
    margin-bottom: 14px;
    border-radius: 2px;
  }

  .stage-link.lit {
    background: #10b981;
  }

  .kpi-row {
    display: grid;
    grid-template-columns: 1.5fr 0.8fr 0.9fr 0.8fr;
    gap: 6px;
    padding-top: 6px;
    border-top: 1px solid var(--hud-panel-border);
  }

  .kpi {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
  }

  .kpi-label {
    font-size: 10px;
    color: var(--hud-text-dim);
  }

  .kpi-val {
    font-size: 12px;
    font-weight: 600;
  }

  .queue-line {
    font-size: 10.5px;
    color: var(--hud-text-dim);
  }

  .queue-line.waiting {
    color: var(--hud-warn-text);
  }

  .spark {
    width: 100%;
    height: 46px;
    background: var(--hud-canvas-bg);
    border: 1px solid var(--hud-canvas-border);
    border-radius: 6px;
    display: block;
  }

  .spark.mini {
    height: 28px;
  }

  .grid-line {
    stroke: var(--hud-grid-line);
    stroke-width: 0.8;
    stroke-dasharray: 2 2;
  }

  .bar-tok {
    fill: #ef4444;
  }

  .bar-tx {
    fill: #0ea5e9;
  }

  .bar-rx {
    fill: #10b981;
  }

  .slice-bar {
    display: flex;
    gap: 3px;
    height: 24px;
  }

  .slice-seg {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 4px;
    padding: 0 7px;
    border-radius: 5px;
    font-size: 10px;
    font-weight: 600;
    overflow: hidden;
    white-space: nowrap;
  }

  .slice-seg.helper-a {
    background: var(--hud-slice-a-bg);
    border: 1px solid rgba(14, 165, 233, 0.45);
    color: var(--hud-slice-a-text);
  }

  .slice-seg.helper-b {
    background: var(--hud-slice-b-bg);
    border: 1px solid rgba(16, 185, 129, 0.45);
    color: var(--hud-slice-b-text);
  }

  .slice-seg.local {
    background: var(--hud-slice-local-bg);
    border: 1px solid rgba(239, 68, 68, 0.45);
    color: var(--hud-slice-local-text);
  }

  .helper-grid {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .helper-card {
    background: var(--hud-row-bg);
    border: 1px solid var(--hud-row-border);
    border-radius: 7px;
    padding: 7px 8px;
    display: flex;
    flex-direction: column;
    gap: 5px;
  }

  .helper-top,
  .helper-foot {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    font-size: 11px;
  }

  .helper-id {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .mini-dot {
    width: 7px;
    height: 7px;
    border-radius: 999px;
    background: var(--hud-dot-border);
  }

  .mini-dot.connected.a {
    background: #0ea5e9;
    box-shadow: 0 0 6px rgba(14, 165, 233, 0.7);
  }

  .mini-dot.connected.b {
    background: #10b981;
    box-shadow: 0 0 6px rgba(16, 185, 129, 0.7);
  }

  .helper-rates {
    display: flex;
    gap: 8px;
    font-size: 10px;
  }

  .tx {
    color: var(--hud-tx-text);
  }

  .rx {
    color: var(--hud-rx-text);
  }

  .rt-list {
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .rt-row {
    display: grid;
    grid-template-columns: 1.2fr 1.35fr 0.55fr 0.5fr 0.4fr 0.6fr 0.55fr;
    align-items: center;
    gap: 5px;
    padding: 5px 6px;
    border-radius: 6px;
    background: var(--hud-row-bg);
    border: 1px solid var(--hud-row-border);
    font-size: 10.5px;
  }

  .panel-head-actions {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    flex-shrink: 0;
    flex-wrap: nowrap;
  }

  .cancel-load-btn {
    display: inline-flex;
    align-items: center;
    height: 22px;
    border: 1px solid rgba(239, 68, 68, 0.45);
    background: rgba(239, 68, 68, 0.12);
    color: var(--hud-accent-text);
    border-radius: 999px;
    padding: 0 8px;
    font-size: 10px;
    font-weight: 600;
    white-space: nowrap;
    flex-shrink: 0;
    cursor: pointer;
    transition: background 0.14s ease, border-color 0.14s ease;
  }

  .cancel-load-btn:hover:not(:disabled) {
    background: rgba(239, 68, 68, 0.22);
    border-color: rgba(239, 68, 68, 0.75);
  }

  .cancel-load-btn:disabled {
    opacity: 0.55;
    cursor: default;
  }

  .rt-cancel-btn {
    border: 1px solid rgba(239, 68, 68, 0.5);
    background: rgba(239, 68, 68, 0.14);
    color: var(--hud-accent-text);
    border-radius: 4px;
    padding: 1px 6px;
    font-size: 9.5px;
    font-weight: 700;
    text-transform: uppercase;
    cursor: pointer;
  }

  .rt-cancel-btn:hover:not(:disabled) {
    background: rgba(239, 68, 68, 0.28);
  }

  .rt-cancel-btn:disabled {
    opacity: 0.5;
    cursor: default;
  }

  .rt-row.live {
    border-color: rgba(239, 68, 68, 0.5);
    background: rgba(239, 68, 68, 0.08);
  }

  .rt-route {
    color: var(--hud-text-muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }

  .rt-head {
    flex-wrap: wrap;
    gap: 6px;
  }

  .rt-head-left {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 2px 8px;
    min-width: 0;
    flex: 1 1 auto;
  }

  .rt-head-left .panel-label {
    flex: none;
  }

  .rt-loaded {
    font-size: 10px;
    max-width: 100%;
  }

  .rt-controls {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-wrap: wrap;
  }

  .rt-seg {
    display: inline-flex;
    align-items: center;
    padding: 2px;
    border-radius: 7px;
    background: var(--hud-toggle-bg);
    border: 1px solid var(--hud-toggle-border);
    gap: 1px;
  }

  .rt-seg-btn {
    border: 0;
    background: transparent;
    color: var(--hud-text-muted);
    font-size: 10px;
    font-weight: 600;
    padding: 2px 6px;
    border-radius: 5px;
    cursor: pointer;
    line-height: 1.35;
  }

  .rt-seg-btn:hover {
    color: var(--hud-text);
  }

  .rt-seg-btn.active {
    background: var(--hud-toggle-active-bg);
    color: var(--hud-toggle-active-text);
    box-shadow: 0 1px 2px rgba(0, 0, 0, 0.12), 0 0 0 0.5px var(--hud-toggle-border);
  }

  .rt-meta-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 6px 10px;
    flex-wrap: wrap;
    font-size: 10.5px;
  }

  .rt-caller-filters {
    display: flex;
    align-items: center;
    gap: 4px;
    flex-wrap: wrap;
  }

  .rt-filter-pill {
    display: inline-flex;
    align-items: center;
    gap: 4px;
    border: 1px solid var(--hud-pill-border);
    background: transparent;
    color: var(--hud-text-muted);
    padding: 2px 7px;
    border-radius: 999px;
    font-size: 10px;
    font-weight: 600;
    cursor: pointer;
  }

  .rt-filter-pill:hover {
    color: var(--hud-text);
    border-color: var(--hud-text-muted);
  }

  .rt-filter-pill.active {
    background: var(--hud-pill-bg);
    color: var(--hud-text);
    border-color: var(--hud-text-muted);
  }

  .rt-dot {
    width: 6px;
    height: 6px;
    border-radius: 50%;
    flex: 0 0 auto;
  }

  .dot-public {
    background: #f59e0b;
  }

  .dot-circle {
    background: #3b82f6;
  }

  .dot-local {
    background: #ef4444;
  }

  .rt-stats {
    display: flex;
    align-items: center;
    gap: 9px;
    font-size: 10px;
    color: var(--hud-text-muted);
  }

  .rt-stats strong {
    color: var(--hud-text);
    font-weight: 650;
  }

  .rt-chart-wrap {
    border: 1px solid var(--hud-canvas-border);
    border-radius: 9px;
    background: var(--hud-canvas-bg);
    padding: 6px 6px 4px;
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .rt-chart-svg {
    width: 100%;
    height: 128px;
    display: block;
    overflow: visible;
  }

  .rt-grid-line {
    stroke: var(--hud-panel-border);
    stroke-width: 1;
    stroke-dasharray: 2 3;
  }

  .rt-axis-text {
    fill: var(--hud-text-dim);
    font-size: 9px;
    font-family: ui-monospace, "SF Mono", Menlo, monospace;
  }

  .rt-bar-public {
    fill: #f59e0b;
    opacity: 0.9;
  }

  .rt-bar-circle {
    fill: #3b82f6;
    opacity: 0.9;
  }

  .rt-bar-local {
    fill: #ef4444;
    opacity: 0.85;
  }

  .rt-bar-group:hover rect:not([fill="transparent"]) {
    opacity: 1;
  }

  .rt-series-line {
    stroke: #ef4444;
    stroke-width: 1.75;
    stroke-linejoin: round;
    stroke-linecap: round;
  }

  .rt-pt {
    stroke: var(--hud-canvas-bg);
    stroke-width: 1;
  }

  .rt-pt-public {
    fill: #f59e0b;
  }

  .rt-pt-circle {
    fill: #3b82f6;
  }

  .rt-pt-local {
    fill: #ef4444;
  }

  .rt-pt-warm {
    fill: #9ca3af;
  }

  .rt-pt-pulse {
    fill: rgba(245, 158, 11, 0.28);
  }

  .rt-hover-strip {
    display: flex;
    align-items: center;
    gap: 8px;
    /* One line, always there: pointing at a bar must not move the list below. */
    height: 22px;
    overflow: hidden;
    white-space: nowrap;
    font-size: 10px;
    color: var(--hud-text-muted);
    padding: 2px 4px 0;
    border-top: 1px solid var(--hud-panel-border);
  }

  .rt-caller-tag {
    display: inline-flex;
    align-items: center;
    padding: 1px 6px;
    border-radius: 999px;
    font-size: 9.5px;
    font-weight: 650;
    width: fit-content;
    max-width: 100%;
  }

  .tag-public {
    color: var(--hud-warn-text);
    background: rgba(245, 158, 11, 0.14);
  }

  .tag-circle {
    color: var(--hud-slice-a-text);
    background: rgba(59, 130, 246, 0.14);
  }

  .tag-local {
    color: var(--hud-text-muted);
    background: var(--hud-pill-bg);
  }

  .tag-warm {
    color: var(--hud-text-dim);
    background: var(--hud-pill-bg);
  }

  .rt-state {
    text-align: right;
    text-transform: uppercase;
    font-weight: 700;
    font-size: 9.5px;
    color: var(--hud-text-muted);
  }

  .rt-state.ok {
    color: var(--hud-rx-text);
  }

  .rt-state.live {
    color: var(--hud-accent-text);
  }

  .rt-state.err {
    color: var(--hud-warn-text);
  }

  .mono {
    font-family: ui-monospace, "SF Mono", Menlo, monospace;
  }

  .accent {
    color: var(--hud-accent-text);
  }

  .dim {
    color: var(--hud-text-dim);
  }

  .truncate {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .empty-note {
    margin: 2px 0;
    font-size: 11px;
    line-height: 1.45;
  }

  /* Two lines per request: seven columns do not fit a narrow window or panel. */
  @container monitor (max-width: 460px) {
    .rt-row {
      grid-template-columns: minmax(0, 1fr) repeat(3, auto) auto;
      gap: 3px 9px;
    }

    .rt-model {
      grid-area: 1 / 1 / 2 / 5;
    }

    .rt-state {
      grid-area: 1 / 5;
    }

    .rt-num {
      text-align: right;
    }
  }

  /* Responsive compact layout for small / corner-tucked windows */
  @container monitor (max-width: 390px) {
    .hud {
      padding: 0 8px 10px;
      gap: 6px;
    }

    .panel {
      padding: 8px;
      gap: 6px;
    }

    .header-lead {
      min-width: 48px;
    }

    .privacy-tag,
    .pin-label {
      display: none;
    }

    .flow-legend {
      flex-wrap: wrap;
      gap: 4px 8px;
      justify-content: flex-start;
    }
  }

  @container monitor (max-width: 340px) {
    .header-lead {
      min-width: 0;
    }

    .hud-root:not(.docked) .hud-header {
      grid-template-columns: auto 1fr auto;
    }

    .panel-label {
      font-size: 10px;
    }
  }
</style>
