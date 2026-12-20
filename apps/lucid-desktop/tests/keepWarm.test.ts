// Unit tests for the Models sheet's Keep Warm switch (pinned cluster models).
// Run with `npm test`.
import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  MAX_PINNED_CLUSTER_MODELS,
  isModelPinned,
  keepWarmControl,
  type DaemonStatus,
  type ModelEntry,
} from "../src/lib/api.ts";

type Model = Parameters<typeof keepWarmControl>[0];
type Status = NonNullable<Parameters<typeof keepWarmControl>[1]>;

const CID = "ab".repeat(32);

function model(overrides: Partial<ModelEntry> = {}): Model {
  return {
    name: "qwen3:latest",
    cid: CID,
    on_device: true,
    providing: true,
    source: "local",
    ...overrides,
  };
}

function status(overrides: Partial<DaemonStatus> = {}): Status {
  return {
    cluster_enabled: true,
    tor_socks5_active: false,
    pinned_cluster_models: [],
    public_donate_enabled: false,
    public_donate_cluster_models: false,
    paused_reason: null,
    ...overrides,
  };
}

describe("isModelPinned", () => {
  test("the daemon's per-model flag wins", () => {
    assert.equal(isModelPinned(model({ pinned: true }), []), true);
    assert.equal(isModelPinned(model({ pinned: false }), ["qwen3"]), false);
  });

  test("older daemons fall back to the status pin list", () => {
    for (const pin of ["qwen3", "QWEN3:latest", " qwen3:latest ", CID.toUpperCase()]) {
      assert.equal(isModelPinned(model(), [pin]), true, pin);
    }
    assert.equal(isModelPinned(model(), ["qwen3:8b"]), false);
    assert.equal(isModelPinned(model({ cid: null }), [CID]), false);
    assert.equal(isModelPinned(model(), null), false);
  });
});

describe("keepWarmControl", () => {
  test("shown only for provided on-device models while cluster sharing is on", () => {
    assert.equal(keepWarmControl(model(), status()).visible, true);
    assert.equal(keepWarmControl(model(), status({ cluster_enabled: false })).visible, false);
    assert.equal(keepWarmControl(model(), status({ tor_socks5_active: true })).visible, false);
    assert.equal(keepWarmControl(model({ providing: false }), status()).visible, false);
    assert.equal(keepWarmControl(model({ on_device: false }), status()).visible, false);
    assert.equal(keepWarmControl(model({ source: "network" }), status()).visible, false);
    assert.equal(keepWarmControl(model({ public_pool: true }), status()).visible, false);
    assert.equal(keepWarmControl(model(), null).visible, false);
    assert.equal(keepWarmControl(model(), undefined).visible, false);
  });

  test("reflects the pin and explains what it does", () => {
    const off = keepWarmControl(model(), status());
    assert.equal(off.pinned, false);
    assert.match(off.help, /idle timeouts/);

    const on = keepWarmControl(model({ pinned: true }), status({ pinned_cluster_models: ["qwen3:latest"] }));
    assert.equal(on.pinned, true);
    assert.match(on.help, /Trusted Circle/);
    assert.doesNotMatch(on.help, /Public Pool/);

    const publicPool = keepWarmControl(
      model({ pinned: true }),
      status({ public_donate_enabled: true, public_donate_cluster_models: true }),
    );
    assert.match(publicPool.help, /Public Pool/);

    // Both Public Pool toggles are needed before it is mentioned.
    const donateOnly = keepWarmControl(model({ pinned: true }), status({ public_donate_enabled: true }));
    assert.doesNotMatch(donateOnly.help, /Public Pool/);

    const paused = keepWarmControl(model({ pinned: true }), status({ paused_reason: "battery" }));
    assert.match(paused.help, /paused/);
  });

  test("the pin limit blocks new pins but never unpinning", () => {
    const full = Array.from({ length: MAX_PINNED_CLUSTER_MODELS }, (_, i) => `model-${i}`);
    const blocked = keepWarmControl(model({ pinned: false }), status({ pinned_cluster_models: full }));
    assert.equal(blocked.atLimit, true);
    assert.match(blocked.help, new RegExp(`Up to ${MAX_PINNED_CLUSTER_MODELS}`));

    const pinnedAtLimit = keepWarmControl(
      model({ pinned: true }),
      status({ pinned_cluster_models: full }),
    );
    assert.equal(pinnedAtLimit.atLimit, false);

    const room = keepWarmControl(model(), status({ pinned_cluster_models: full.slice(1) }));
    assert.equal(room.atLimit, false);
  });
});
