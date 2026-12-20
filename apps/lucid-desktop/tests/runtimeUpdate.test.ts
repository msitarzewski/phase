import assert from "node:assert/strict";
import { runtimeUpdateButton } from "../src/lib/api.ts";

// Run under both the native desktop suite and Vitest.
const { test } = process.env.VITEST ? await import("vitest") : await import("node:test");

const legacy = { installed_tag: "b12977", latest_tag: "b13526", update_available: true };

test("shows the available runtime upgrade and both release tags", () => {
  assert.deepEqual(runtimeUpdateButton(legacy, false, false), {
    label: "Update Runtime (b12977 → b13526)",
    disabled: false,
  });
});

test("keeps updates disabled in Tor mode and during an install", () => {
  assert.equal(runtimeUpdateButton(legacy, true, false)?.disabled, true);
  assert.equal(runtimeUpdateButton(legacy, false, true)?.disabled, true);
});

test("hides updates for older daemons and after upgrading", () => {
  assert.equal(runtimeUpdateButton({}, false, false), null);
  assert.equal(runtimeUpdateButton({ ...legacy, installed_tag: "b13526", update_available: false }, false, false), null);
});
