import assert from "node:assert/strict";
import { describe, test } from "node:test";

import { helpersToSave, moveGpu, orderGpus, THIS_DEVICE } from "../src/lib/gpuOrder.ts";

describe("orderGpus", () => {
  test("puts this device first until the user places it", () => {
    assert.deepEqual(orderGpus(["laptop", "imac"], []), [THIS_DEVICE, "laptop", "imac"]);
    assert.deepEqual(orderGpus(["laptop", "imac"], ["imac"]), [THIS_DEVICE, "imac", "laptop"]);
  });

  test("follows the saved order, adds new helpers last and drops removed ones", () => {
    const saved = ["rtx", THIS_DEVICE, "gone", "laptop"];
    assert.deepEqual(orderGpus(["imac", "laptop", "rtx"], saved), [
      "rtx",
      THIS_DEVICE,
      "laptop",
      "imac",
    ]);
  });
});

describe("helpersToSave", () => {
  test("keeps each saved helper's place, whatever order the list shows", () => {
    // Weights 70,10,20 are for a, b and this device.
    assert.deepEqual(helpersToSave(["b", "a"], ["a", "b"]), ["a", "b"]);
    assert.deepEqual(helpersToSave(["new", "b", "a"], ["a", "b"]), ["a", "b", "new"]);
    assert.deepEqual(helpersToSave(["c", "a"], ["a", "b", "c"]), ["a", "c"]);
    assert.deepEqual(helpersToSave(["b", "a"], []), ["b", "a"]);
  });
});

describe("moveGpu", () => {
  const order = ["a", "b", "c", "d"];

  test("moves one device up or down and stays inside the list", () => {
    assert.deepEqual(moveGpu(order, "d", 0), ["d", "a", "b", "c"]);
    assert.deepEqual(moveGpu(order, "a", 2), ["b", "c", "a", "d"]);
    assert.deepEqual(moveGpu(order, "b", 99), ["a", "c", "d", "b"]);
    assert.deepEqual(order, ["a", "b", "c", "d"]);
  });

  test("returns the same list when nothing moves", () => {
    assert.equal(moveGpu(order, "a", -1), order);
    assert.equal(moveGpu(order, "missing", 1), order);
  });
});
