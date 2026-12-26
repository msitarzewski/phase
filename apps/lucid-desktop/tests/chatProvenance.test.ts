// Unit tests for the route / verification provenance helpers in
// src/lib/chatClient.ts. Run with `npm test`.
import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  PUBLIC_POOL_DISCLOSURE,
  buildProvenanceRecord,
  earnedVerification,
  evidenceVerificationLabel,
  extractLeakedReActToolCall,
  formatProvenanceToolsBadge,
  isEvidenceVerified,
  isPublicPoolChat,
  turnScopeProblem,
  mergeTurnEvidence,
  normalizeEvidence,
  parseRouteClass,
  parseVerificationState,
  canContinueReply,
  replyTruncated,
  restoreStoredEvidence,
  routeLabel,
  routePermitsLocalTools,
  storeEvidence,
  verificationLabel,
  type ChatEvidence,
  type RouteClass,
  type VerificationState,
} from "../src/lib/chatClient.ts";

const ROUTES: RouteClass[] = ["local", "trusted-circle", "trusted-circle-sharded", "public-pool", "unknown"];
const VERIFICATIONS: VerificationState[] = [
  "local",
  "receipt-verified",
  "canary-qualified",
  "spot-checked",
  "unknown",
];

function evidence(route: RouteClass, verification: VerificationState, receipt: boolean | null = null): ChatEvidence {
  return { routed_via: null, receipt_verified: receipt, trust_label: null, route, verification };
}

test("Stop suppresses a fresh length-limited tool round but preserves an existing continuation", () => {
  assert.equal(replyTruncated("length", true, false), false);
  assert.equal(replyTruncated("length", false, false), true);
  assert.equal(replyTruncated("stop", false, false), false);
  assert.equal(replyTruncated(null, true, true), true);
  assert.equal(replyTruncated("stop", false, true), false);
  const partial = { role: "assistant", inHistory: false, truncated: true };
  assert.equal(canContinueReply(partial), false);
  assert.equal(canContinueReply({ ...partial, inHistory: true }), true);
  assert.equal(canContinueReply({ ...partial, role: "user", inHistory: true }), false);
});

describe("route and verification parsing", () => {
  test("allowlisted values round-trip", () => {
    for (const route of ROUTES) assert.equal(parseRouteClass(route), route);
    for (const state of VERIFICATIONS) assert.equal(parseVerificationState(state), state);
  });

  test("anything else fails closed to unknown, never local", () => {
    for (const hostile of [
      "Local",
      "LOCAL",
      " local",
      "local ",
      "local,public-pool",
      "peer",
      "",
      "public_pool",
      null,
      undefined,
      1,
      true,
      ["local"],
      { route: "local" },
    ]) {
      assert.equal(parseRouteClass(hostile), "unknown", String(hostile));
      assert.equal(parseVerificationState(hostile), "unknown", String(hostile));
    }
  });

  test("labels match the product copy", () => {
    assert.deepEqual(
      ROUTES.map(routeLabel),
      ["Local", "Trusted Circle", "Trusted Circle · Sharded", "Public Pool", "Unknown"],
    );
    assert.deepEqual(
      VERIFICATIONS.map(verificationLabel),
      ["Local", "Receipt Verified", "Canary Qualified", "Spot-Checked", "Unverified"],
    );
    assert.equal(
      PUBLIC_POOL_DISCLOSURE,
      "Public Pool · Pseudonymous — a volunteer provider can read this conversation",
    );
  });
});

describe("verification must be earned", () => {
  test("claims are checked against the route and the receipt", () => {
    const cases: [RouteClass, VerificationState, boolean | null, VerificationState][] = [
      ["local", "local", null, "local"],
      ["local", "receipt-verified", true, "unknown"],
      ["public-pool", "local", true, "unknown"],
      ["public-pool", "canary-qualified", null, "canary-qualified"],
      ["public-pool", "canary-qualified", false, "unknown"],
      ["public-pool", "receipt-verified", null, "unknown"],
      ["public-pool", "receipt-verified", true, "receipt-verified"],
      ["public-pool", "spot-checked", true, "spot-checked"],
      ["trusted-circle", "canary-qualified", true, "unknown"],
      ["trusted-circle", "spot-checked", true, "spot-checked"],
      ["trusted-circle", "receipt-verified", false, "unknown"],
      ["trusted-circle-sharded", "local", null, "local"],
      ["trusted-circle-sharded", "local", false, "unknown"],
      ["trusted-circle-sharded", "receipt-verified", true, "receipt-verified"],
      ["trusted-circle-sharded", "spot-checked", true, "unknown"],
      ["unknown", "receipt-verified", true, "unknown"],
      ["unknown", "local", null, "unknown"],
    ];
    for (const [route, claim, receipt, expected] of cases) {
      assert.equal(earnedVerification(route, claim, receipt), expected, `${route} ${claim} ${receipt}`);
    }
  });

  test("native evidence is re-checked and legacy fields fill in", () => {
    assert.equal(normalizeEvidence(null), null);
    assert.deepEqual(
      normalizeEvidence({
        routed_via: "peer",
        receipt_verified: true,
        trust_label: null,
        route: "public-pool",
        verification: "receipt-verified",
      }),
      { ...evidence("public-pool", "receipt-verified", true), routed_via: "peer" },
    );
    const forged = normalizeEvidence({ routed_via: "local", route: "LOCAL", verification: "local" })!;
    assert.equal(forged.route, "unknown");
    assert.equal(forged.verification, "unknown");
    const overclaim = normalizeEvidence({ route: "public-pool", verification: "local" })!;
    assert.equal(overclaim.verification, "unknown");

    const legacy = normalizeEvidence({
      routed_via: "peer",
      receipt_verified: true,
      trust_label: "remote-receipt-verified",
    })!;
    assert.equal(legacy.route, "trusted-circle");
    assert.equal(legacy.verification, "receipt-verified");
    const pending = normalizeEvidence({ routed_via: "peer", receipt_verified: null, trust_label: "remote-pending" })!;
    assert.equal(pending.verification, "unknown");
    const local = normalizeEvidence({ routed_via: "local", receipt_verified: null, trust_label: "local" })!;
    assert.deepEqual([local.route, local.verification], ["local", "local"]);
    const missing = normalizeEvidence({ receipt_verified: true })!;
    assert.deepEqual([missing.route, missing.verification], ["unknown", "unknown"]);
    const strayLegacy = normalizeEvidence({ routed_via: "public", trust_label: "verified" })!;
    assert.equal(strayLegacy.routed_via, null);
    assert.equal(strayLegacy.trust_label, null);
  });
});

describe("local tools", () => {
  test("run only for known, non-public routes", () => {
    assert.deepEqual(
      ROUTES.filter(routePermitsLocalTools),
      ["local", "trusted-circle", "trusted-circle-sharded"],
    );
  });

  test("a chat is public by model or by any pool reply, and stays so", () => {
    assert.equal(isPublicPoolChat("pool/llama3", ["pool/llama3"], []), true);
    assert.equal(isPublicPoolChat("llama3", ["pool/llama3"], []), false);
    assert.equal(isPublicPoolChat("", ["pool/llama3"], [null, undefined]), false);
    // Switching to a local model after a pool reply does not make it private.
    assert.equal(
      isPublicPoolChat("llama3", [], [evidence("local", "local"), evidence("public-pool", "unknown")]),
      true,
    );
    assert.equal(
      isPublicPoolChat("llama3", [], [evidence("trusted-circle", "receipt-verified", true), evidence("unknown", "unknown")]),
      false,
    );
  });
});

describe("saved chats", () => {

  test("a turn stops when the chat is no longer what it was built for", () => {
    const own = { model: "llama3", publicPool: false };
    assert.equal(turnScopeProblem(own, { ...own }), null);
    // The same name can move to the Public Pool while an approval waits.
    const moved = { model: "llama3", publicPool: isPublicPoolChat("llama3", ["llama3"], [evidence("local", "local")]) };
    assert.match(turnScopeProblem(own, moved) ?? "", /this chat was private, and llama3 now runs on the Public Pool/);
    assert.match(turnScopeProblem(own, { model: "pool/x", publicPool: true }) ?? "", /Public Pool/);
    assert.match(turnScopeProblem(own, { model: "", publicPool: true }) ?? "", /its model now runs/);
    assert.match(turnScopeProblem(own, { model: "qwen3", publicPool: false }) ?? "", /the model for this chat changed/);
    assert.match(turnScopeProblem({ model: "pool/x", publicPool: true }, own) ?? "", /the model for this chat changed/);
  });

  test("route and verification survive a save and reload", () => {
    for (const route of ROUTES) {
      for (const verification of VERIFICATIONS) {
        for (const receipt of [true, false, null]) {
          const earned = earnedVerification(route, verification, receipt);
          const original = evidence(route, earned, receipt);
          const restored = restoreStoredEvidence(storeEvidence(original))!;
          assert.equal(restored.route, route);
          assert.equal(restored.verification, earned, `${route} ${verification} ${receipt}`);
          assert.equal(restored.receipt_verified, receipt);
        }
      }
    }
  });

  test("chats saved before route and verification existed still load", () => {
    const cases: [Record<string, unknown>, RouteClass, VerificationState][] = [
      [{ routed_via: "local", trust_label: "local", receipt_verified: null }, "local", "local"],
      [
        { routed_via: "peer", trust_label: "remote-receipt-verified", receipt_verified: true },
        "trusted-circle",
        "receipt-verified",
      ],
      [{ routed_via: "peer", trust_label: "remote-spot-checked", receipt_verified: true }, "trusted-circle", "spot-checked"],
      [{ routed_via: "peer", trust_label: "remote-pending", receipt_verified: null }, "trusted-circle", "unknown"],
      [
        { routed_via: "trusted-circle-sharded", trust_label: "trusted-circle-sharded", receipt_verified: true },
        "trusted-circle-sharded",
        "receipt-verified",
      ],
      [
        { routed_via: "trusted-circle-sharded", trust_label: "trusted-circle-sharded", receipt_verified: null },
        "trusted-circle-sharded",
        "unknown",
      ],
      [{ routed_via: null, trust_label: null, receipt_verified: null }, "unknown", "unknown"],
      [{}, "unknown", "unknown"],
    ];
    for (const [stored, route, verification] of cases) {
      const restored = restoreStoredEvidence(stored)!;
      assert.deepEqual([restored.route, restored.verification], [route, verification], JSON.stringify(stored));
    }
    assert.equal(restoreStoredEvidence(null), null);
    assert.equal(restoreStoredEvidence(undefined), null);
  });

  test("an edited history file cannot upgrade a reply", () => {
    for (const [stored, route, verification] of [
      [{ routed_via: "public-pool", trust_label: "local", receipt_verified: true }, "public-pool", "unknown"],
      [{ routed_via: "public-pool", trust_label: "receipt-verified", receipt_verified: false }, "public-pool", "unknown"],
      [{ routed_via: "Local", trust_label: "local", receipt_verified: true }, "unknown", "unknown"],
      [{ routed_via: "local", trust_label: "spot-checked", receipt_verified: true }, "local", "unknown"],
    ] as const) {
      const restored = restoreStoredEvidence(stored)!;
      assert.deepEqual([restored.route, restored.verification], [route, verification], JSON.stringify(stored));
    }
  });
});

describe("turn evidence merge", () => {
  test("the most exposed route wins across rounds", () => {
    const pool = evidence("public-pool", "canary-qualified");
    const local = evidence("local", "local");
    assert.equal(mergeTurnEvidence(pool, local), pool);
    assert.equal(mergeTurnEvidence(local, pool), pool);
    const unknown = evidence("unknown", "unknown");
    assert.equal(mergeTurnEvidence(pool, unknown), pool);
    assert.equal(mergeTurnEvidence(unknown, evidence("trusted-circle", "receipt-verified", true)), unknown);
    assert.equal(mergeTurnEvidence(evidence("trusted-circle-sharded", "unknown"), local).route, "trusted-circle-sharded");
  });

  test("a later verified round never upgrades the turn", () => {
    const verified = evidence("trusted-circle", "receipt-verified", true);
    const unverified = evidence("trusted-circle", "unknown", false);
    assert.equal(mergeTurnEvidence(unverified, verified), unverified);
    assert.equal(mergeTurnEvidence(verified, unverified), unverified);
    const spot = evidence("public-pool", "spot-checked", true);
    const canary = evidence("public-pool", "canary-qualified");
    assert.equal(mergeTurnEvidence(spot, canary), canary);
    // Equal evidence keeps the latest round.
    const again = evidence("trusted-circle", "receipt-verified", true);
    assert.equal(mergeTurnEvidence(verified, again), again);
  });

  test("missing evidence keeps what is known", () => {
    const local = evidence("local", "local");
    assert.equal(mergeTurnEvidence(null, local), local);
    assert.equal(mergeTurnEvidence(local, null), local);
    assert.equal(mergeTurnEvidence(undefined, undefined), null);
  });
});

describe("extractLeakedReActToolCall", () => {
  const allowed = new Set(["generate_image", "mesh_generate_video"]);

  test("parses Gemma 4 ReAct JSON with stringified action_input", () => {
    const leaked = `{
  "action": "generate_image",
  "action_input": "{ \\"prompt\\": \\"A mosquito on a sewing needle\\" }"
}`;
    const call = extractLeakedReActToolCall(leaked, allowed);
    assert.deepEqual(call, {
      id: "react-generate_image",
      function: {
        name: "generate_image",
        arguments: { prompt: "A mosquito on a sewing needle" },
      },
    });
  });

  test("parses fenced JSON and object action_input or name/arguments", () => {
    const fenced = "```json\n{\"action\":\"mesh_generate_video\",\"action_input\":{\"prompt\":\"waves\",\"duration_seconds\":5}}\n```";
    assert.deepEqual(extractLeakedReActToolCall(fenced, allowed), {
      id: "react-mesh_generate_video",
      function: {
        name: "mesh_generate_video",
        arguments: { prompt: "waves", duration_seconds: 5 },
      },
    });
    const named = "{\"name\":\"generate_image\",\"arguments\":{\"prompt\":\"cat\"}}";
    assert.deepEqual(extractLeakedReActToolCall(named, allowed)?.function, {
      name: "generate_image",
      arguments: { prompt: "cat" },
    });
  });

  test("rejects unoffered tools, extra keys, prose, and malformed inner JSON", () => {
    assert.equal(
      extractLeakedReActToolCall('{"action":"run_shell","action_input":"{}"}', allowed),
      null,
    );
    assert.equal(
      extractLeakedReActToolCall('Here is an example: {"action":"generate_image","action_input":"{}"}', allowed),
      null,
    );
    assert.equal(
      extractLeakedReActToolCall('{"action":"generate_image","action_input":"not-json"}', allowed),
      null,
    );
    assert.equal(
      extractLeakedReActToolCall('{"action":"generate_image","action_input":"[1,2,3]"}', allowed),
      null,
    );
    assert.equal(
      extractLeakedReActToolCall('{"action":"generate_image","action_input":{},"extra":1}', allowed),
      null,
    );
  });
});

describe("sharded verification & provenance tool summary", () => {
  test("locally coordinated sharded replies display Local Coordinator and verified styling", () => {
    const shardedLocal = evidence("trusted-circle-sharded", "local", null);
    assert.equal(evidenceVerificationLabel(shardedLocal), "Local Coordinator");
    assert.equal(isEvidenceVerified(shardedLocal), true);

    const shardedUnknown = evidence("trusted-circle-sharded", "unknown", false);
    assert.equal(evidenceVerificationLabel(shardedUnknown), "Unverified");
    assert.equal(isEvidenceVerified(shardedUnknown), false);

    const singleLocal = evidence("local", "local", null);
    assert.equal(evidenceVerificationLabel(singleLocal), "Local");
    assert.equal(isEvidenceVerified(singleLocal), false);

    assert.equal(
      evidenceVerificationLabel(evidence("public-pool", "receipt-verified", true)),
      "Receipt Verified",
    );
    assert.equal(isEvidenceVerified(evidence("public-pool", "receipt-verified", true)), true);
  });

  test("formatProvenanceToolsBadge covers zero-tool, multi-tool, none-offered, and legacy turns", () => {
    assert.equal(formatProvenanceToolsBadge(0, 16), "Tools: 0 called (16 offered)");
    assert.equal(formatProvenanceToolsBadge(2, 16), "Tools: 2 called (16 offered)");
    assert.equal(formatProvenanceToolsBadge(2, null), "Tools: 2 called");
    assert.equal(formatProvenanceToolsBadge(0, 0), "Tools: none offered");
    assert.equal(formatProvenanceToolsBadge(0, null), null);
  });

  test("buildProvenanceRecord includes sanitized tool counts and invoked names only", () => {
    const record = buildProvenanceRecord({
      evidence: evidence("trusted-circle-sharded", "local", null),
      model: "Qwen 4 35B",
      shardSummary: "2-GPU Sharded · Metal 30L + pipx CUDA 10L",
      toolsOffered: 16,
      toolActivities: [],
    });
    assert.deepEqual(record, {
      route: "trusted-circle-sharded",
      verification: "local",
      receipt_verified: null,
      model: "Qwen 4 35B",
      sharded_gpus: "2-GPU",
      tools_offered: 16,
      tools_called: 0,
      tools_invoked: [],
      spec: "phase-receipt:v1",
    });

    const withTool = buildProvenanceRecord({
      evidence: evidence("local", "local", null),
      model: "Qwen 4 35B",
      toolsOffered: 16,
      toolActivities: [{ name: "Web Search", status: "done" }],
    });
    assert.equal(withTool.tools_called, 1);
    assert.deepEqual(withTool.tools_invoked, [{ name: "Web Search", status: "done" }]);
  });
});
