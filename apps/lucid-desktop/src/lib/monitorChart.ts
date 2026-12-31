import type { TelemetryRequest } from "./api";

export type CallerKind = "public" | "circle" | "local" | "warm";
export type CallerFilter = "all" | "public" | "circle" | "local";
export type TimeRangeKey = "live" | "15m" | "1h" | "24h";
export type ChartMetricKey = "activity" | "tok_s" | "ttft" | "total";

export interface TimeRangeSpec {
  key: TimeRangeKey;
  label: string;
  /** Completes "in the last …". */
  span: string;
  windowMs: number;
  bucketCount: number;
}

export const TIME_RANGES: readonly TimeRangeSpec[] = [
  { key: "live", label: "Live", span: "2 minutes", windowMs: 2 * 60_000, bucketCount: 24 },
  { key: "15m", label: "15m", span: "15 minutes", windowMs: 15 * 60_000, bucketCount: 30 },
  { key: "1h", label: "1h", span: "hour", windowMs: 60 * 60_000, bucketCount: 30 },
  { key: "24h", label: "24h", span: "24 hours", windowMs: 24 * 60 * 60_000, bucketCount: 24 },
];

export const CHART_METRICS: readonly { key: ChartMetricKey; label: string }[] = [
  { key: "activity", label: "Activity" },
  { key: "tok_s", label: "tok/s" },
  { key: "ttft", label: "TTFT" },
  { key: "total", label: "Total" },
];

export function classifyRequestCaller(
  req: Pick<TelemetryRequest, "endpoint" | "route">,
): CallerKind {
  if (req.endpoint === "activate") return "warm";
  if (req.endpoint === "public" || req.route === "public-pool") return "public";
  if (req.endpoint === "circle") return "circle";
  return "local";
}

export function callerLabel(kind: CallerKind): string {
  switch (kind) {
    case "public":
      return "Public Pool";
    case "circle":
      return "Circle";
    case "warm":
      return "Warm";
    default:
      return "Local";
  }
}

/** The line under the chart while nothing is pointed at. */
export function describeWindow(
  total: number,
  range: Pick<TimeRangeSpec, "span">,
  filter: CallerFilter,
): string {
  const kind = filter === "all" ? "" : `${callerLabel(filter)} `;
  const noun = total === 1 ? "request" : "requests";
  return `${total === 0 ? "No" : total} ${kind}${noun} in the last ${range.span}`;
}

export function formatRequestRouteBadge(
  req: Pick<TelemetryRequest, "endpoint" | "route">,
  helperCount: number,
): string {
  const caller = classifyRequestCaller(req);
  const sharded =
    req.route === "trusted-circle-sharded"
      ? helperCount > 0
        ? `${helperCount + 1}-GPU`
        : "Sharded"
      : null;
  if (caller === "public") return sharded ? `Public · ${sharded}` : "Public Pool";
  if (caller === "circle") return sharded ? `Circle · ${sharded}` : "Circle";
  if (caller === "warm") return sharded ? `Warm · ${sharded}` : "Warm";
  if (sharded) return `${sharded} Sharded`;
  if (req.route === "peer") return "Circle Peer";
  if (req.route === "local") return "Local GPU";
  if (!req.route) return "Routing";
  return "Local";
}

export interface RoundTripBucket {
  index: number;
  startMs: number;
  endMs: number;
  totalCount: number;
  publicCount: number;
  circleCount: number;
  localCount: number;
  avgValue: number | null;
  minValue: number | null;
  maxValue: number | null;
  samples: TelemetryRequest[];
}

export interface RoundTripPoint {
  id: number;
  timestampMs: number;
  xFrac: number;
  value: number;
  caller: CallerKind;
  isLive: boolean;
  req: TelemetryRequest;
}

export interface RoundTripSummary {
  total: number;
  publicCount: number;
  circleCount: number;
  localCount: number;
  avgTokS: number | null;
  p50TtftMs: number | null;
  p95TtftMs: number | null;
  p95TotalMs: number | null;
  totalTokens: number;
}

export interface RoundTripChartModel {
  range: TimeRangeSpec;
  metric: ChartMetricKey;
  windowStartMs: number;
  windowEndMs: number;
  buckets: RoundTripBucket[];
  points: RoundTripPoint[];
  filteredRequests: TelemetryRequest[];
  counts: Record<CallerFilter, number>;
  summary: RoundTripSummary;
  maxY: number;
}

export function percentile(sortedValues: readonly number[], q: number): number | null {
  if (sortedValues.length === 0) return null;
  const clamped = Math.max(0, Math.min(1, q));
  const idx = Math.ceil(clamped * sortedValues.length) - 1;
  return sortedValues[Math.max(0, Math.min(sortedValues.length - 1, idx))] ?? null;
}

function metricValueFor(req: TelemetryRequest, metric: ChartMetricKey): number | null {
  switch (metric) {
    case "tok_s":
      return Number.isFinite(req.tok_per_s) && req.tok_per_s > 0 ? req.tok_per_s : null;
    case "ttft":
      return typeof req.ttft_ms === "number" && Number.isFinite(req.ttft_ms) && req.ttft_ms >= 0
        ? req.ttft_ms
        : null;
    case "total": {
      const dur = req.total_ms ?? req.elapsed_ms;
      return typeof dur === "number" && Number.isFinite(dur) && dur >= 0 ? dur : null;
    }
    case "activity":
      return 1;
  }
}

function requestTimestampMs(req: TelemetryRequest, nowMs: number): number {
  if (typeof req.started_at_ms === "number" && Number.isFinite(req.started_at_ms) && req.started_at_ms > 0) {
    return req.started_at_ms;
  }
  return nowMs;
}

function niceMaxY(rawMax: number, metric: ChartMetricKey): number {
  if (!Number.isFinite(rawMax) || rawMax <= 0) {
    return metric === "activity" ? 4 : metric === "tok_s" ? 40 : 1000;
  }
  if (metric === "activity") {
    return Math.max(4, Math.ceil(rawMax));
  }
  const padded = rawMax * 1.15;
  const exp = Math.pow(10, Math.floor(Math.log10(padded)));
  const frac = padded / exp;
  const nice = frac <= 1 ? 1 : frac <= 2 ? 2 : frac <= 5 ? 5 : 10;
  return nice * exp;
}

export function formatChartAxisValue(value: number, metric: ChartMetricKey): string {
  if (!Number.isFinite(value) || value < 0) return "0";
  if (metric === "activity") return `${Math.round(value)}`;
  if (metric === "tok_s") return `${value >= 100 ? Math.round(value) : value.toFixed(0)} t/s`;
  if (value >= 1000) return `${(value / 1000).toFixed(value >= 10_000 ? 0 : 1)}s`;
  return `${Math.round(value)}ms`;
}

export function formatClockTick(timestampMs: number, rangeKey: TimeRangeKey): string {
  const d = new Date(timestampMs);
  if (rangeKey === "24h") {
    return d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
  }
  if (rangeKey === "live") {
    return d.toLocaleTimeString([], { minute: "2-digit", second: "2-digit" });
  }
  return d.toLocaleTimeString([], { hour: "numeric", minute: "2-digit" });
}

export function buildRoundTripChart(
  activeRequests: readonly TelemetryRequest[],
  recentRequests: readonly TelemetryRequest[],
  rangeKey: TimeRangeKey,
  metric: ChartMetricKey,
  callerFilter: CallerFilter,
  nowMs: number = Date.now(),
): RoundTripChartModel {
  const range = TIME_RANGES.find((r) => r.key === rangeKey) ?? TIME_RANGES[0];
  const windowEndMs = nowMs;
  const windowStartMs = nowMs - range.windowMs;
  const bucketMs = range.windowMs / range.bucketCount;

  // Deduplicate by request ID (active takes precedence over recent).
  const seen = new Set<number>();
  const inWindow: TelemetryRequest[] = [];
  for (const list of [activeRequests, recentRequests]) {
    for (const req of list) {
      if (seen.has(req.id)) continue;
      const ts = requestTimestampMs(req, nowMs);
      const isLive = req.total_ms === null;
      if (!isLive && ts < windowStartMs) continue;
      seen.add(req.id);
      inWindow.push(req);
    }
  }

  const counts: Record<CallerFilter, number> = { all: 0, public: 0, circle: 0, local: 0 };
  for (const req of inWindow) {
    const caller = classifyRequestCaller(req);
    if (caller === "warm") continue;
    counts.all += 1;
    counts[caller] += 1;
  }

  const filteredRequests = inWindow.filter((req) => {
    const caller = classifyRequestCaller(req);
    if (callerFilter === "all") return true;
    return caller === callerFilter;
  });

  const buckets: RoundTripBucket[] = Array.from({ length: range.bucketCount }, (_, index) => ({
    index,
    startMs: windowStartMs + index * bucketMs,
    endMs: windowStartMs + (index + 1) * bucketMs,
    totalCount: 0,
    publicCount: 0,
    circleCount: 0,
    localCount: 0,
    avgValue: null,
    minValue: null,
    maxValue: null,
    samples: [],
  }));

  const bucketValues: number[][] = Array.from({ length: range.bucketCount }, () => []);
  const points: RoundTripPoint[] = [];
  const tokValues: number[] = [];
  const ttftValues: number[] = [];
  const totalValues: number[] = [];
  let totalTokens = 0;

  // Sort chronologically for clean line plots.
  const chronological = [...filteredRequests].sort(
    (a, b) => requestTimestampMs(a, nowMs) - requestTimestampMs(b, nowMs),
  );

  for (const req of chronological) {
    const caller = classifyRequestCaller(req);
    if (caller === "warm") continue;
    const isLive = req.total_ms === null;
    const ts = Math.max(windowStartMs, Math.min(windowEndMs, requestTimestampMs(req, nowMs)));
    const rawIdx = Math.floor((ts - windowStartMs) / bucketMs);
    const idx = Math.max(0, Math.min(range.bucketCount - 1, rawIdx));
    const bucket = buckets[idx];
    bucket.totalCount += 1;
    if (caller === "public") bucket.publicCount += 1;
    else if (caller === "circle") bucket.circleCount += 1;
    else bucket.localCount += 1;
    bucket.samples.push(req);

    totalTokens += Math.max(0, req.tokens || 0);
    if (req.tok_per_s > 0 && Number.isFinite(req.tok_per_s)) tokValues.push(req.tok_per_s);
    if (typeof req.ttft_ms === "number" && Number.isFinite(req.ttft_ms) && req.ttft_ms >= 0) {
      ttftValues.push(req.ttft_ms);
    }
    const dur = req.total_ms ?? req.elapsed_ms;
    if (typeof dur === "number" && Number.isFinite(dur) && dur >= 0) {
      totalValues.push(dur);
    }

    const v = metricValueFor(req, metric);
    if (v !== null) {
      bucketValues[idx].push(v);
      points.push({
        id: req.id,
        timestampMs: ts,
        xFrac: range.windowMs > 0 ? (ts - windowStartMs) / range.windowMs : 1,
        value: v,
        caller,
        isLive,
        req,
      });
    }
  }

  let rawMax = 0;
  for (let i = 0; i < buckets.length; i++) {
    const vals = bucketValues[i];
    if (metric === "activity") {
      rawMax = Math.max(rawMax, buckets[i].totalCount);
    } else if (vals.length > 0) {
      const sum = vals.reduce((a, b) => a + b, 0);
      const min = Math.min(...vals);
      const max = Math.max(...vals);
      buckets[i].avgValue = sum / vals.length;
      buckets[i].minValue = min;
      buckets[i].maxValue = max;
      rawMax = Math.max(rawMax, max);
    }
  }

  ttftValues.sort((a, b) => a - b);
  totalValues.sort((a, b) => a - b);

  const summary: RoundTripSummary = {
    total: chronological.filter((r) => classifyRequestCaller(r) !== "warm").length,
    publicCount: counts.public,
    circleCount: counts.circle,
    localCount: counts.local,
    avgTokS:
      tokValues.length > 0
        ? Math.round((tokValues.reduce((a, b) => a + b, 0) / tokValues.length) * 10) / 10
        : null,
    p50TtftMs: percentile(ttftValues, 0.5),
    p95TtftMs: percentile(ttftValues, 0.95),
    p95TotalMs: percentile(totalValues, 0.95),
    totalTokens,
  };

  return {
    range,
    metric,
    windowStartMs,
    windowEndMs,
    buckets,
    points,
    filteredRequests,
    counts,
    summary,
    maxY: niceMaxY(rawMax, metric),
  };
}

export interface ServingActivitySummary {
  liveCaller: "public" | "circle" | null;
  liveModel: string | null;
  served1hPublic: number;
  served1hCircle: number;
  served1hTotal: number;
  badgeText: string | null;
  tooltip: string | null;
}

export function summarizeServingActivity(
  activeRequests: readonly TelemetryRequest[],
  recentRequests: readonly TelemetryRequest[],
  nowMs: number = Date.now(),
): ServingActivitySummary {
  const livePublic = activeRequests.find((r) => classifyRequestCaller(r) === "public");
  const liveCircle = activeRequests.find((r) => classifyRequestCaller(r) === "circle");
  const live = livePublic ?? liveCircle ?? null;
  const liveCaller: "public" | "circle" | null = livePublic ? "public" : liveCircle ? "circle" : null;

  const cutoff = nowMs - 60 * 60_000;
  const seen = new Set<number>();
  let served1hPublic = 0;
  let served1hCircle = 0;
  for (const list of [activeRequests, recentRequests]) {
    for (const req of list) {
      if (seen.has(req.id)) continue;
      const caller = classifyRequestCaller(req);
      if (caller !== "public" && caller !== "circle") continue;
      const ts = requestTimestampMs(req, nowMs);
      if (req.total_ms !== null && ts < cutoff) continue;
      seen.add(req.id);
      if (caller === "public") served1hPublic += 1;
      else served1hCircle += 1;
    }
  }
  const served1hTotal = served1hPublic + served1hCircle;

  let badgeText: string | null = null;
  let tooltip: string | null = null;
  if (liveCaller === "public") {
    badgeText = "Serving Public Pool";
    tooltip = `Actively serving a Public Pool request (${live?.model ?? "model"}) · ${served1hTotal} community/circle served in the last hour. Click to open Activity Monitor.`;
  } else if (liveCaller === "circle") {
    badgeText = "Serving Circle";
    tooltip = `Actively serving a Trusted Circle peer (${live?.model ?? "model"}) · ${served1hTotal} community/circle served in the last hour. Click to open Activity Monitor.`;
  } else if (served1hTotal > 0) {
    badgeText = `${served1hTotal} served (1h)`;
    const parts: string[] = [];
    if (served1hPublic > 0) parts.push(`${served1hPublic} Public Pool`);
    if (served1hCircle > 0) parts.push(`${served1hCircle} Circle`);
    tooltip = `${parts.join(" · ")} in the last hour — click to open Activity Monitor.`;
  }

  return {
    liveCaller,
    liveModel: live?.model ?? null,
    served1hPublic,
    served1hCircle,
    served1hTotal,
    badgeText,
    tooltip,
  };
}
