// SPDX-License-Identifier: AGPL-3.0-or-later
import assert from "node:assert/strict";
import { describe, test } from "node:test";
import { finishMcpToolCall, type ToolExecutionResult } from "../src/lib/chatClient.ts";
import {
  buildMcpResponses,
  normalizeMcpForms,
  type McpInputRequired,
  type McpResponses,
} from "../src/lib/mcpElicitation.ts";

function input(round = 1): McpInputRequired {
  return {
    continuation_id: `pending-${round}`,
    round_trip_count: round,
    requests_roots: true,
    forms: [{
      id: "account",
      message: "Confirm account",
      requestedSchema: {
        type: "object",
        required: ["user", "public"],
        properties: {
          user: { type: "string", title: "Name", description: "Account name" },
          public: { type: "boolean" },
          count: { type: "integer", default: 0 },
          ratio: { type: "number", default: 0.25 },
          plan: { type: "string", enum: ["basic", "pro"], default: "basic" },
          discount: { type: "number", enum: [0, 10] },
          renew: { type: "boolean", default: false },
          note: { type: "string" },
        },
      },
    }],
  };
}

describe("MCP form inputs", () => {
  test("checks optional bounds before submitting and keeps enum labels separate from values", () => {
    const request = input();
    const props = request.forms[0].requestedSchema.properties;
    props.user = { type: "string", minLength: 2, maxLength: 3 };
    props.count = { type: "integer", minimum: 1, maximum: 2 };
    props.plan.enumNames = ["Free", "Paid"];
    const forms = normalizeMcpForms(request);
    const [user, , count, , plan] = forms[0].fields;
    const respond = () => buildMcpResponses(forms, false, "accept").forms.account;
    user.value = "🏔";
    assert.throws(respond, /at least 2/);
    user.value = "four";
    assert.throws(respond, /at most 3/);
    user.value = "🏔🏔";
    count.value = 0;
    assert.throws(respond, /minimum/);
    count.value = 3;
    assert.throws(respond, /maximum/);
    count.value = 2;
    assert.deepEqual(plan.enumNames, ["Free", "Paid"]);
    const answer = respond();
    assert.equal(answer.action, "accept");
    assert.equal(answer.content.plan, "basic");
  });

  test("normalizes titles, required flags and typed defaults without mutating the schema", () => {
    const request = input();
    const [form] = normalizeMcpForms(request);
    assert.equal(form.message, "Confirm account");
    assert.deepEqual(form.fields.map((f) => [f.label, f.required, f.value]), [
      ["Name", true, undefined], ["public", true, false], ["count", false, 0],
      ["ratio", false, 0.25], ["plan", false, "basic"], ["discount", false, undefined],
      ["renew", false, false], ["note", false, undefined],
    ]);
    assert.equal(form.fields[0].description, "Account name");
    form.fields[0].value = "Jane";
    assert.equal(normalizeMcpForms(request)[0].fields[0].value, undefined);
  });

  test("accept sends per-request primitive values, omits empty optional inputs and confirms roots", () => {
    const request = input();
    request.forms.push({
      id: "extra", message: "Ready?",
      requestedSchema: { type: "object", properties: {} },
    });
    const forms = normalizeMcpForms(request);
    forms[0].fields[0].value = "Ada";
    forms[0].fields[5].value = 10;
    forms[0].fields[7].value = "";
    assert.deepEqual(buildMcpResponses(forms, true, "accept"), {
      forms: {
        account: {
          action: "accept",
          content: { user: "Ada", public: false, count: 0, ratio: 0.25, plan: "basic", discount: 10, renew: false },
        },
        extra: { action: "accept", content: {} },
      },
      share_roots: true,
    });
    assert.deepEqual(buildMcpResponses([], true, "accept"), { forms: {}, share_roots: true });
    assert.equal(buildMcpResponses(forms, false, "accept").share_roots, false);
  });

  test("decline and cancel skip validation and never attach draft answers or share folders", () => {
    const forms = normalizeMcpForms(input());
    forms[0].fields[7].value = "private draft";
    for (const action of ["decline", "cancel"] as const) {
      assert.deepEqual(buildMcpResponses(forms, true, action), {
        forms: { account: { action } }, share_roots: false,
      });
    }
  });

  test("a cleared numeric input is omitted unless required", () => {
    const forms = normalizeMcpForms(input());
    forms[0].fields[0].value = "Ada";
    const field = forms[0].fields[2];
    field.value = null;
    const answer = buildMcpResponses(forms, false, "accept").forms.account;
    assert.equal(answer.action, "accept");
    assert.equal(Object.hasOwn(answer.content, "count"), false);
    field.required = true;
    assert.throws(() => buildMcpResponses(forms, false, "accept"), /value for count/);
  });

  test("rejects missing required input, oversized text, type mismatches, unsafe integers and invalid enum options", () => {
    for (const [key, bad] of [
      ["user", undefined], ["user", "   "], ["user", 1], ["user", "x".repeat(8193)], ["user", "a\nb"],
      ["public", undefined], ["public", "false"], ["count", 1.2], ["count", 2 ** 53],
      ["ratio", NaN], ["ratio", Infinity], ["ratio", "1.5"], ["plan", "alien"],
      ["discount", 12], ["discount", "10"],
    ] as const) {
      const forms = normalizeMcpForms(input());
      forms[0].fields[0].value = "Ada";
      forms[0].fields.find((f) => f.key === key)!.value = bad;
      assert.throws(() => buildMcpResponses(forms, false, "accept"), /value for/);
    }
  });

  test("rejects unsafe identifiers and excessive fields across the entire card", () => {
    for (const key of ["__proto__", "prototype", "constructor", "", "a\nb"]) {
      const request = input();
      request.forms[0].id = key;
      assert.throws(() => normalizeMcpForms(request), /name/);
      request.forms[0].id = "safe";
      request.forms[0].requestedSchema.properties = { [key]: { type: "string" } };
      assert.throws(() => normalizeMcpForms(request), /name/);
    }
    const request = input();
    request.forms.push({ ...input().forms[0], id: "second" });
    assert.equal(normalizeMcpForms(request).length, 2);
    request.forms[1].requestedSchema.properties.extra = { type: "boolean" };
    assert.throws(() => normalizeMcpForms(request), /Too many/);
  });
});

const source = "MCP · Test server";
const complete = { source, ok: true, output: "complete" };
const pending = (round: number): ToolExecutionResult => ({
  source, ok: false, output: "", input_required: input(round),
});

describe("MCP input round trips", () => {
  test("stays on the same tool through forms, state-only and roots requests until the final result", async () => {
    const resumed: [string, McpResponses][] = [];
    const shown: number[] = [];
    const result = await finishMcpToolCall(pending(1), new AbortController().signal, async (card, label) => {
      shown.push(card.round_trip_count);
      assert.equal(label, source);
      return buildMcpResponses(normalizeMcpForms(card), card.requests_roots, card.forms.length ? "cancel" : "accept");
    }, {
      async resumeMcpToolCall(id, responses) {
        resumed.push([id, responses]);
        if (resumed.length === 3) return complete;
        const next = pending(resumed.length + 1);
        next.input_required!.forms = [];
        next.input_required!.requests_roots = resumed.length === 2;
        return next;
      },
      async discardMcpToolCall() { assert.fail("unexpected discard"); },
    });
    assert.deepEqual(shown, [1, 3]);
    assert.deepEqual(resumed, [
      ["pending-1", { forms: { account: { action: "cancel" } }, share_roots: false }],
      ["pending-2", { forms: {}, share_roots: false }],
      ["pending-3", { forms: {}, share_roots: true }],
    ]);
    assert.equal(result, complete);
  });

  test("drops a fourth challenge without showing a card or retrying", async () => {
    let resumed = 0;
    const discarded: string[] = [];
    await assert.rejects(finishMcpToolCall(pending(1), new AbortController().signal,
      async (card) => buildMcpResponses(normalizeMcpForms(card), true, "decline"),
      {
        async resumeMcpToolCall() { return pending(++resumed + 1); },
        async discardMcpToolCall(id) { discarded.push(id); },
      }), /round/);
    assert.equal(resumed, 3);
    assert.deepEqual(discarded, ["pending-4"]);
  });

  test("Stop discards pending or late cards, including a response racing a thread switch", async () => {
    for (const phase of ["initial", "card", "submit", "resume"]) {
      const controller = new AbortController();
      const discarded: string[] = [];
      if (phase === "initial") controller.abort();
      const result = await finishMcpToolCall(pending(1), controller.signal, async (card) => {
        assert.equal(controller.signal.aborted, false);
        if (phase === "card" || phase === "submit") controller.abort();
        if (phase === "card") return null;
        return buildMcpResponses(normalizeMcpForms(card), true, "decline");
      }, {
        async resumeMcpToolCall() {
          assert.equal(phase, "resume");
          controller.abort();
          return pending(2);
        },
        async discardMcpToolCall(id) { discarded.push(id); },
      });
      assert.equal(result, null);
      assert.deepEqual(discarded, [phase === "resume" ? "pending-2" : "pending-1"]);
    }
  });

  test("a thread switch can finish before a slow resume replies, without displaying its next card", async () => {
    const controller = new AbortController();
    const started = Promise.withResolvers<void>();
    const reply = Promise.withResolvers<ToolExecutionResult>();
    const discarded = Promise.withResolvers<string>();
    const shown: string[] = [];
    const result = finishMcpToolCall(pending(1), controller.signal, async (card) => {
      shown.push(card.continuation_id);
      const forms = normalizeMcpForms(card);
      forms[0].fields[0].value = "Ada";
      return buildMcpResponses(forms, true, "accept");
    }, {
      async resumeMcpToolCall() {
        started.resolve();
        return reply.promise;
      },
      async discardMcpToolCall(id) { discarded.resolve(id); },
    });
    await started.promise;
    controller.abort();
    assert.equal(await result, null);
    reply.resolve(pending(2));
    assert.equal(await discarded.promise, "pending-2");
    assert.deepEqual(shown, ["pending-1"]);
  });
});
