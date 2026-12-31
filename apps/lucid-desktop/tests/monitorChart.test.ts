import assert from "node:assert/strict";
import { describe, test } from "node:test";

import type { TelemetryRequest } from "../src/lib/api.ts";
import {
  TIME_RANGES,
  buildRoundTripChart,
  classifyRequestCaller,
  describeWindow,
  formatRequestRouteBadge,
  percentile,
  summarizeServingActivity,
} from "../src/lib/monitorChart.ts";

function makeReq(overrides: Partial<TelemetryRequest> & { id: number }): TelemetryRequest {
  return {
    endpoint: "chat",
    model: "deepseek-v4.1-flash",
    phase: "done",
    route: "local",
    trust_label: "local",
    started_at_ms: 1_000_000,
    elapsed_ms: 2_000,
    ttft_ms: 400,
    total_ms: 2_000,
    tokens: 90,
    tok_per_s: 50,
    done_reason: "stop",
    ...overrides,
  };
}

describe("monitorChart caller classification and route badges", () => {
  test("distinguishes Public Pool, Circle, Local, and Warm cleanly", () => {
    const pub = makeReq({ id: 1, endpoint: "public", route: "public-pool" });
    const circle = makeReq({ id: 2, endpoint: "circle", route: "trusted-circle-sharded" });
    const local = makeReq({ id: 3, endpoint: "chat", route: "trusted-circle-sharded" });
    const warm = makeReq({ id: 4, endpoint: "activate", route: "local" });

    assert.equal(classifyRequestCaller(pub), "public");
    assert.equal(classifyRequestCaller(circle), "circle");
    assert.equal(classifyRequestCaller(local), "local");
    assert.equal(classifyRequestCaller(warm), "warm");

    assert.equal(formatRequestRouteBadge(pub, 1), "Public Pool");
    assert.equal(formatRequestRouteBadge(circle, 1), "Circle · 2-GPU");
    assert.equal(formatRequestRouteBadge(local, 1), "2-GPU Sharded");
    assert.equal(formatRequestRouteBadge(warm, 0), "Warm");

    const peerDelegated = makeReq({ id: 5, endpoint: "chat", route: "peer" });
    const resolving = makeReq({ id: 6, endpoint: "chat", route: null, phase: "resolving" });
    assert.equal(formatRequestRouteBadge(peerDelegated, 1), "Circle Peer");
    assert.equal(formatRequestRouteBadge(resolving, 1), "Routing");
  });
});

describe("monitorChart line under the chart", () => {
  test("says how many requests the window holds, and which kind", () => {
    const text = (total: number, key: string, filter: "all" | "public" | "circle" | "local") =>
      describeWindow(total, TIME_RANGES.find((range) => range.key === key)!, filter);
    assert.equal(text(0, "live", "all"), "No requests in the last 2 minutes");
    assert.equal(text(1, "1h", "all"), "1 request in the last hour");
    assert.equal(text(0, "15m", "public"), "No Public Pool requests in the last 15 minutes");
    assert.equal(text(7, "24h", "circle"), "7 Circle requests in the last 24 hours");
    assert.equal(text(2, "live", "local"), "2 Local requests in the last 2 minutes");
  });

  test("names each window by its real length", () => {
    const minutes = { "2 minutes": 2, "15 minutes": 15, hour: 60, "24 hours": 1440 };
    assert.deepEqual(
      Object.fromEntries(TIME_RANGES.map((range) => [range.span, range.windowMs / 60_000])),
      minutes,
    );
  });
});

describe("monitorChart bucketing, percentiles, and caller filtering", () => {
  test("computes caller counts, buckets, and p50/p95 stats across time windows", () => {
    const now = 1_797_144_000_000;
    const recent = [
      makeReq({ id: 1, endpoint: "public", route: "public-pool", started_at_ms: now - 10_000, ttft_ms: 200, total_ms: 1500, tok_per_s: 60, tokens: 80 }),
      makeReq({ id: 2, endpoint: "public", route: "public-pool", started_at_ms: now - 40_000, ttft_ms: 500, total_ms: 3000, tok_per_s: 40, tokens: 120 }),
      makeReq({ id: 3, endpoint: "circle", route: "local", started_at_ms: now - 5 * 60_000, ttft_ms: 300, total_ms: 2200, tok_per_s: 50, tokens: 100 }),
      makeReq({ id: 4, endpoint: "chat", route: "local", started_at_ms: now - 45 * 60_000, ttft_ms: 900, total_ms: 5000, tok_per_s: 30, tokens: 140 }),
      makeReq({ id: 5, endpoint: "public", route: "public-pool", started_at_ms: now - 3 * 60 * 60_000, ttft_ms: 1000, total_ms: 6000, tok_per_s: 25, tokens: 150 }),
    ];

    const live = buildRoundTripChart([], recent, "live", "activity", "all", now);
    assert.equal(live.counts.all, 2);
    assert.equal(live.counts.public, 2);
    assert.equal(live.counts.circle, 0);
    assert.equal(live.summary.avgTokS, 50);
    assert.equal(live.summary.p50TtftMs, 200);
    assert.equal(live.summary.p95TtftMs, 500);

    const hour = buildRoundTripChart([], recent, "1h", "ttft", "all", now);
    assert.equal(hour.counts.all, 4);
    assert.equal(hour.counts.public, 2);
    assert.equal(hour.counts.circle, 1);
    assert.equal(hour.counts.local, 1);
    assert.equal(hour.points.length, 4);

    const onlyCircle = buildRoundTripChart([], recent, "1h", "tok_s", "circle", now);
    assert.equal(onlyCircle.filteredRequests.length, 1);
    assert.equal(onlyCircle.summary.avgTokS, 50);

    const day = buildRoundTripChart([], recent, "24h", "activity", "all", now);
    assert.equal(day.counts.all, 5);
    assert.equal(day.counts.public, 3);
  });

  test("percentile handles empty and sorted arrays", () => {
    assert.equal(percentile([], 0.95), null);
    assert.equal(percentile([100, 200, 300, 400, 500], 0.5), 300);
    assert.equal(percentile([100, 200, 300, 400, 500], 0.95), 500);
  });
});

describe("summarizeServingActivity ambient badge", () => {
  test("surfaces active Public Pool / Circle jobs and 1h served totals", () => {
    const now = 20_000_000;
    const activePub = makeReq({ id: 10, endpoint: "public", route: "public-pool", started_at_ms: now - 1000, total_ms: null, phase: "streaming" });
    const liveSummary = summarizeServingActivity([activePub], [], now);
    assert.equal(liveSummary.liveCaller, "public");
    assert.equal(liveSummary.badgeText, "Serving Public Pool");
    assert.equal(liveSummary.served1hPublic, 1);

    const pastCircle = makeReq({ id: 11, endpoint: "circle", route: "local", started_at_ms: now - 10 * 60_000 });
    const stalePublic = makeReq({ id: 12, endpoint: "public", route: "public-pool", started_at_ms: now - 2 * 60 * 60_000 });
    const idleSummary = summarizeServingActivity([], [pastCircle, stalePublic], now);
    assert.equal(idleSummary.liveCaller, null);
    assert.equal(idleSummary.served1hCircle, 1);
    assert.equal(idleSummary.served1hPublic, 0);
    assert.equal(idleSummary.badgeText, "1 served (1h)");

    const localOnly = summarizeServingActivity([], [makeReq({ id: 13, endpoint: "chat", started_at_ms: now - 1000 })], now);
    assert.equal(localOnly.badgeText, null);
  });
});
