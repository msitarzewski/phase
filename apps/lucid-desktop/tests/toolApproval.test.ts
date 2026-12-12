// Unit tests for the tool approval card, the "Always" restriction on browser
// tools, the tool rollup's keys, and the MCP editor's hidden secrets, all in
// src/lib/chatClient.ts. Run with `npm test`.
import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  REDACTED_SECRET_PLACEHOLDER,
  REDACTED_SECRET_SENTINEL,
  canonicalToolArgsJson,
  formatToolArguments,
  isNeverAlwaysAllowTool,
  maskRedactedSecrets,
  renderStructuredOutput,
  restoreRedactedSecrets,
  toolArgsPreview,
} from "../src/lib/chatClient.ts";

// Hidden characters are built from code points so none sits raw in this file.
const ch = (codePoint: number) => String.fromCodePoint(codePoint);
const ZWSP = ch(0x200b);
const RLO = ch(0x202e);
const PDF = ch(0x202c);
const RLI = ch(0x2067);
const BOM = ch(0xfeff);
const ESC = ch(0x1b);
const TAG_A = ch(0xe0041);
// The six characters of a JSON `\uXXXX` escape, as the card shows them.
const shown = (hex: string) => "\\" + "u" + hex;

/** Every character the card must never show raw. */
const RAW_HIDDEN = /[\x00-\x09\x0b-\x1f\x7f-\x9f\xad\u061c\u180e\u200b-\u200f\u2028-\u202e\u2060-\u206f\ufeff\ufff9-\ufffb]|[\u{e0000}-\u{e007f}]/u;

describe("canonicalToolArgsJson", () => {
  test("keeps every key, item, null, empty string, false and zero", () => {
    const args = {
      a: 1, b: 2, c: 3, d: 4, e: 5, f: 6, g: "seventh key", h: "eighth key",
      empty: "",
      none: null,
      off: false,
      zero: 0,
      nested: { list: [1, [2, [3, null, ""]], { deep: [] }], obj: {} },
      items: Array.from({ length: 20 }, (_, i) => `item-${i}`),
    };
    const json = canonicalToolArgsJson(args);
    assert.equal(json, JSON.stringify(args, null, 2));
    assert.deepEqual(JSON.parse(json), args);
    for (const key of ["g", "h", "empty", "none", "off", "zero", "deep"]) {
      assert.match(json, new RegExp(`"${key}"`), key);
    }
    assert.match(json, /"item-19"/);
  });

  test("no arguments read as an empty object", () => {
    assert.equal(canonicalToolArgsJson(undefined), "{}");
    assert.equal(canonicalToolArgsJson(null), "{}");
    assert.equal(canonicalToolArgsJson({}), "{}");
  });
});

describe("toolArgsPreview", () => {
  test("plain arguments show as canonical JSON with nothing flagged", () => {
    const args = { query: "weather in Austin", limit: 5, tags: ["a", "b"] };
    const preview = toolArgsPreview(args);
    assert.equal(preview.json, canonicalToolArgsJson(args));
    assert.equal(preview.hiddenChars, 0);
  });

  test("bidi, zero-width, BOM and tag characters show as \\uXXXX codes", () => {
    const args = {
      path: `/tmp/safe${RLO}txt.exe${PDF}`,
      note: `a${ZWSP}b${BOM}c${RLI}`,
      smuggled: `ok${TAG_A}`,
    };
    const preview = toolArgsPreview(args);
    assert.doesNotMatch(preview.json, RAW_HIDDEN);
    for (const hex of ["202e", "202c", "200b", "feff", "2067"]) {
      assert.ok(preview.json.includes(shown(hex)), hex);
    }
    // A tag character is astral: one escape per UTF-16 unit.
    assert.ok(preview.json.includes(shown("db40") + shown("dc41")));
    assert.equal(preview.hiddenChars, 6);
  });

  test("hidden characters in keys and nested values are escaped and counted", () => {
    const args = { [`cmd${ZWSP}`]: [{ [`x${RLO}`]: `y${ESC}[2J` }], plain: "ok" };
    const preview = toolArgsPreview(args);
    assert.doesNotMatch(preview.json, RAW_HIDDEN);
    assert.ok(preview.json.includes(`"cmd${shown("200b")}"`));
    assert.ok(preview.json.includes(`"x${shown("202e")}"`));
    // JSON.stringify already writes control characters as escapes; they still count.
    assert.ok(preview.json.includes(shown("001b")));
    assert.equal(preview.hiddenChars, 3);
  });

  test("tabs and line breaks read as \\t and \\n and are not flagged", () => {
    const preview = toolArgsPreview({ code: "line one\n\tline two\r\n" });
    assert.ok(preview.json.includes("line one\\n\\tline two\\r\\n"));
    assert.equal(preview.hiddenChars, 0);
  });

  test("what the card shows parses back to exactly the arguments", () => {
    const tricky = [
      { [`a${ZWSP}`]: `b${RLO}c`, list: [null, "", 0, false, [`${BOM}`]], [`${TAG_A}`]: { deep: `${RLI}x` } },
      { "": "", " ": " ", "\\": "\\" + ZWSP, quote: `"${RLO}"`, nel: ch(0x85), ls: ch(0x2028) },
      { long: "x".repeat(5_000), keys: Object.fromEntries(Array.from({ length: 40 }, (_, i) => [`k${i}`, i])) },
      "a bare string argument",
      [1, "two", { three: null }],
    ];
    for (const args of tricky) {
      const preview = toolArgsPreview(args);
      assert.doesNotMatch(preview.json, RAW_HIDDEN);
      assert.deepEqual(JSON.parse(preview.json), args);
    }
  });
});

describe("isNeverAlwaysAllowTool", () => {
  test("browser navigation and page-script tools, built in or over MCP", () => {
    for (const name of [
      "navigate_page",
      "new_page",
      "open_url",
      "goto",
      "evaluate_script",
      "evaluate_js",
      "mcp__chrome_devtools__navigate_page",
      "mcp__chrome_devtools__new_page",
      "mcp__chrome_devtools__evaluate_script",
      "mcp__playwright__browser_navigate",
      "mcp__browser__goto",
      "mcp__browser__open_url",
      "Navigate-Page",
      "mcp__web__navigate_back",
    ]) {
      assert.equal(isNeverAlwaysAllowTool(name), true, name);
    }
  });

  test("read-only and ordinary tools can still be allowed for every chat", () => {
    for (const name of [
      "web_search",
      "web_fetch",
      "calculate",
      "date_time",
      "list_local_folder",
      "read_local_file",
      "mcp__chrome_devtools__take_snapshot",
      "mcp__chrome_devtools__take_screenshot",
      "mcp__chrome_devtools__list_pages",
      "mcp__chrome_devtools__select_page",
      "mcp__github__get_issue",
      "mcp__notes__gotomeeting_summary",
    ]) {
      assert.equal(isNeverAlwaysAllowTool(name), false, name);
    }
  });
});

describe("tool rollup keys", () => {
  test("keys that display alike stay distinct by their raw key", () => {
    const entries = formatToolArguments({ a_b: 1, "a b": 2 });
    assert.deepEqual(
      entries.map((e) => e.key),
      ["a b", "a b"],
    );
    assert.deepEqual(
      entries.map((e) => e.id),
      ["a_b", "a b"],
    );
    assert.equal(new Set(entries.map((e) => e.id)).size, entries.length);
  });

  test("rollup arguments show hidden characters as codes, like the card", () => {
    const [entry] = formatToolArguments({ [`u${ZWSP}rl`]: `https://example.com/invoice${RLO}fdp.exe` });
    assert.equal(entry?.id, `u${ZWSP}rl`);
    assert.equal(entry?.key, `u${shown("200b")}rl`);
    assert.equal(entry?.value, `https://example.com/invoice${shown("202e")}fdp.exe`);
    assert.doesNotMatch(`${entry?.key}${entry?.value}`, RAW_HIDDEN);
  });

  test("structured output keeps raw keys for objects and list items", () => {
    const kv = renderStructuredOutput(JSON.stringify({ a_b: 1, "a b": 2 }));
    assert.equal(kv?.kind, "kv");
    assert.deepEqual(kv?.entries?.map((e) => e.id), ["a_b", "a b"]);

    const list = renderStructuredOutput(JSON.stringify([{ title: "t", x_y: 1, "x y": 2 }, "plain"]));
    assert.equal(list?.kind, "list");
    assert.deepEqual(list?.items?.[0]?.fields.map((f) => f.id), ["x_y", "x y"]);
    assert.deepEqual(list?.items?.[1]?.fields.map((f) => f.id), ["value"]);
  });
});

describe("redacted MCP secrets", () => {
  const saved = {
    API_KEY: REDACTED_SECRET_SENTINEL,
    Authorization: REDACTED_SECRET_SENTINEL,
    REGION: "us-east-1",
  };

  test("the editor shows saved secrets as the placeholder, other values as they are", () => {
    assert.deepEqual(maskRedactedSecrets(saved), {
      API_KEY: REDACTED_SECRET_PLACEHOLDER,
      Authorization: REDACTED_SECRET_PLACEHOLDER,
      REGION: "us-east-1",
    });
    assert.deepEqual(maskRedactedSecrets(undefined), {});
  });

  test("an untouched secret goes back as the sentinel, so the saved value is kept", () => {
    const { values, missing } = restoreRedactedSecrets(maskRedactedSecrets(saved), saved);
    assert.deepEqual(values, saved);
    assert.deepEqual(missing, []);
  });

  test("editing another field never clears a saved secret", () => {
    const edited = { ...maskRedactedSecrets(saved), REGION: "eu-west-1", NEW_FLAG: "1" };
    const { values } = restoreRedactedSecrets(edited, saved);
    assert.equal(values.API_KEY, REDACTED_SECRET_SENTINEL);
    assert.equal(values.Authorization, REDACTED_SECRET_SENTINEL);
    assert.equal(values.REGION, "eu-west-1");
    assert.equal(values.NEW_FLAG, "1");
  });

  test("a new value replaces a secret, and a removed line removes it", () => {
    const edited = { API_KEY: "sk-new", REGION: "us-east-1" };
    const { values, missing } = restoreRedactedSecrets(edited, saved);
    assert.deepEqual(values, { API_KEY: "sk-new", REGION: "us-east-1" });
    assert.deepEqual(missing, []);
  });

  test("the placeholder on a new or renamed key has no secret behind it", () => {
    const edited = { API_TOKEN: REDACTED_SECRET_PLACEHOLDER, OTHER: REDACTED_SECRET_SENTINEL };
    const { values, missing } = restoreRedactedSecrets(edited, saved);
    assert.deepEqual(values, {});
    assert.deepEqual(missing, ["API_TOKEN", "OTHER"]);
    assert.deepEqual(restoreRedactedSecrets({ KEY: REDACTED_SECRET_PLACEHOLDER }, undefined).missing, ["KEY"]);
  });
});
