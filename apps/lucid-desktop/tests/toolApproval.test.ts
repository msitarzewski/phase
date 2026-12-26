// Unit tests for the tool approval card, the "Always" restriction on browser
// tools, the tool rollup's keys, tool search, and the MCP editor's hidden secrets, all in
// src/lib/chatClient.ts. Run with `npm test`.
import assert from "node:assert/strict";
import { describe, test } from "node:test";

import {
  REDACTED_SECRET_PLACEHOLDER,
  REDACTED_SECRET_SENTINEL,
  TOOL_SEARCH_GROUP_MAX,
  TOOL_SEARCH_MIN_CHARS,
  TOOL_SEARCH_NAME,
  MAX_REQUEST_TOOL_BYTES,
  MAX_REQUEST_TOOLS,
  withLoadedTools,
  answerToolSearch,
  extractLeakedReActToolCall,
  canonicalToolArgsJson,
  formatToolArguments,
  fitRequest,
  isNeverAlwaysAllowTool,
  maskRedactedSecrets,
  planToolSearch,
  renderStructuredOutput,
  restoreRedactedSecrets,
  toolArgsPreview,
  type ActiveToolSpec,
} from "../src/lib/chatClient.ts";
import { applyCalibration, contextBudget, estimateRequestTokens, toolRoom } from "../src/lib/contextManager.ts";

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
      // `page.goto`, whose cleaned name carries a tag.
      "mcp__web__1a2b3c4d__page_goto",
    ]) {
      assert.equal(isNeverAlwaysAllowTool(name), true, name);
    }
  });

  test("the tool's spec decides when its name was cut", () => {
    const cut = `mcp__web__1a2b3c4d__browser_${"x".repeat(46)}`;
    assert.equal(isNeverAlwaysAllowTool(cut), false);
    assert.equal(isNeverAlwaysAllowTool(cut, { never_always: true }), true);
    assert.equal(isNeverAlwaysAllowTool(cut, { never_always: false }), false);
    // A spec never lifts the rule, and tools without one keep the name check.
    assert.equal(isNeverAlwaysAllowTool("mcp__web__page_goto", { never_always: false }), true);
    assert.equal(isNeverAlwaysAllowTool("mcp__web__page_goto", null), true);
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

describe("tool search", () => {
  const spec = (name: string, source: string, description = "Do it. More words that are only sent once loaded."): ActiveToolSpec => ({
    name,
    display_name: name,
    source,
    safe_auto_approve: false,
    never_always: false,
    definition: {
      type: "function",
      function: { name, description, parameters: { type: "object", properties: { a: { type: "string", description: "x".repeat(300) } } } },
    },
  });
  const server = (slug: string, count: number, description?: string) =>
    Array.from({ length: count }, (_, i) => spec(`mcp__${slug}__t${i}`, `MCP · ${slug}`, description));
  const nameOf = (definition: unknown) => (definition as { function: { name: string } }).function.name;
  const listOf = (search: unknown[]) => (search[0] as { function: { description: string } }).function.description;
  const call = (name: string, args: unknown = {}) => ({ id: "c1", function: { name, arguments: args } });
  const calculate = spec("calculate", "Built-in");

  test("a few small MCP tools are sent in full, as before", () => {
    const tools = [calculate, ...server("mini", 2)];
    const plan = planToolSearch(tools);
    assert.ok(JSON.stringify(tools).length < TOOL_SEARCH_MIN_CHARS);
    assert.deepEqual(plan.direct, tools.map((t) => t.definition));
    assert.deepEqual(plan.search, []);
    assert.equal(plan.deferred.size, 0);
    assert.equal(answerToolSearch(call(TOOL_SEARCH_NAME, { names: ["x"] }), plan.deferred, new Set(), []), null);
  });

  test("large MCP servers are listed by name; built-in tools stay direct", () => {
    const tools = [calculate, ...server("web", 12)];
    const plan = planToolSearch(tools);
    assert.deepEqual(plan.direct.map(nameOf), ["calculate"]);
    assert.deepEqual(plan.search.map(nameOf), [TOOL_SEARCH_NAME]);
    for (const tool of tools.slice(1)) assert.ok(listOf(plan.search).includes(`- ${tool.name}: Do it\n`) || listOf(plan.search).endsWith(`- ${tool.name}: Do it`));
    assert.ok(!listOf(plan.search).includes("only sent once loaded"));
  });

  test("loading only appends, and keeps the order tools were loaded in", () => {
    const tools = [calculate, ...server("web", 12), ...server("db", 12)];
    const { direct, search, deferred } = planToolSearch(tools);
    const before = [...direct, ...search];
    assert.deepEqual(withLoadedTools(before, [], deferred), before);
    const after = withLoadedTools(before, ["mcp__db__t1", "mcp__web__t0", "mcp__gone__t9"], deferred);
    assert.deepEqual(after.slice(0, before.length), before);
    assert.deepEqual(after.slice(before.length).map(nameOf), ["mcp__db__t1", "mcp__web__t0"]);
    assert.deepEqual(withLoadedTools(after, ["mcp__db__t2", "mcp__db__t1"], deferred).map(nameOf), [
      ...after.map(nameOf),
      "mcp__db__t2",
    ]);
  });

  test("a request never outgrows lucidd's tool limits; the newest tools stay", () => {
    const tools = [...Array.from({ length: 4 }, (_, i) => spec(`builtin_${i}`, "Built-in")), ...server("big", 60)];
    const { direct, search, deferred } = planToolSearch(tools);
    const all = withLoadedTools([...direct, ...search], deferred.keys(), deferred);
    assert.equal(all.length, MAX_REQUEST_TOOLS);
    assert.deepEqual(all.slice(0, 5).map(nameOf), ["builtin_0", "builtin_1", "builtin_2", "builtin_3", TOOL_SEARCH_NAME]);
    assert.equal(nameOf(all[5]), "mcp__big__t1");
    const next = answerToolSearch(call(TOOL_SEARCH_NAME, { names: ["mcp__big__t0"] }), deferred, new Set(all.map(nameOf)), all)!;
    assert.equal(next.definitions.length, MAX_REQUEST_TOOLS);
    assert.equal(nameOf(next.definitions.at(-1)), "mcp__big__t0");
    assert.ok(!next.definitions.map(nameOf).includes("mcp__big__t1"));

    // A server too large to load as a whole still brings the tool asked for.
    const heavy = planToolSearch(server("heavy", 15, "é".repeat(2000).concat("x".repeat(3000))));
    const some = answerToolSearch(call(TOOL_SEARCH_NAME, { names: ["mcp__heavy__t0"] }), heavy.deferred, new Set(), heavy.search)!;
    assert.ok(new TextEncoder().encode(JSON.stringify(some.definitions)).length <= MAX_REQUEST_TOOL_BYTES + 100);
    assert.ok(some.load.length < 15);
    assert.equal(some.load.at(-1), "mcp__heavy__t0");
    assert.deepEqual(some.definitions.slice(1).map(nameOf), some.load);
    assert.ok(some.answer.startsWith(`Loaded: ${some.load.join(", ")}.`));
  });

  test("the list stays inside lucidd's description limit, or everything is sent", () => {
    const wordy = planToolSearch(server("web", 60, "é".repeat(200)));
    assert.equal(wordy.deferred.size, 60);
    assert.ok(new TextEncoder().encode(listOf(wordy.search)).length <= 4096);
    const long = server("s".repeat(60), 60);
    const plan = planToolSearch(long);
    assert.equal(plan.deferred.size, 0);
    assert.equal(plan.direct.length, 60);
  });

  test("one search loads a whole small server, but only the named tool of a big one", () => {
    const tools = [...server("web", TOOL_SEARCH_GROUP_MAX), ...server("big", TOOL_SEARCH_GROUP_MAX + 1)];
    const { deferred, search } = planToolSearch(tools);
    const offered = new Set([TOOL_SEARCH_NAME]);
    const small = answerToolSearch(call(TOOL_SEARCH_NAME, { names: ["mcp__web__t3"] }), deferred, offered, search)!;
    assert.deepEqual([...small.load].sort(), tools.slice(0, TOOL_SEARCH_GROUP_MAX).map((t) => t.name).sort());
    assert.equal(small.load.at(-1), "mcp__web__t3");
    assert.match(small.answer, /Nothing has run yet/);
    const big = answerToolSearch(call(TOOL_SEARCH_NAME, { names: ["mcp__big__t3", "nope", 7] }), deferred, offered, search)!;
    assert.deepEqual(big.load, ["mcp__big__t3"]);
  });

  test("a whole small server never crowds out the chat", () => {
    // 12 tools with long descriptions, in the default 8K window.
    const { deferred, search } = planToolSearch(server("wide", 12, "d".repeat(3500)));
    const budgetTokens = contextBudget(8192, 4096);
    const wire = [{ role: "user" as const, content: "hi" }];
    const tokens = (tools: unknown[], messages = wire) => applyCalibration(estimateRequestTokens(messages, tools), 1);
    const ask = (name: string, from: unknown[], messages = wire) =>
      answerToolSearch(call(TOOL_SEARCH_NAME, { names: [name] }), deferred, new Set(from.map(nameOf)), from, toolRoom(messages, { budgetTokens }))!;
    assert.ok(tokens([...deferred.values()].map((t) => t.definition)) > budgetTokens, "all of them would not fit");

    // The tool asked for comes first, then only as many others as leave half the room free.
    const first = ask("mcp__wide__t5", search);
    assert.equal(first.load.at(-1), "mcp__wide__t5");
    assert.ok(first.load.length > 1 && first.load.length < 12);
    assert.ok(tokens(first.definitions) <= budgetTokens / 2 + tokens([]));
    assert.deepEqual(first.definitions.slice(1).map(nameOf), first.load, "only what fitted is remembered");

    // Another search keeps the new tool and drops the oldest instead of growing.
    const second = ask("mcp__wide__t0", first.definitions);
    assert.equal(nameOf(second.definitions.at(-1)), "mcp__wide__t0");
    assert.ok(tokens(second.definitions) <= budgetTokens / 2 + tokens([]));

    // Asking again for a loaded tool never lets the rest of its server push it out.
    const big = planToolSearch([...server("mix", 6, "d".repeat(3500)), ...server("mix", 7, "d".repeat(18000)).slice(6)]);
    const loadedBig = withLoadedTools(big.search, ["mcp__mix__t6"], big.deferred);
    const again = answerToolSearch(
      call(TOOL_SEARCH_NAME, { names: ["mcp__mix__t6"] }), big.deferred, new Set(loadedBig.map(nameOf)), loadedBig, toolRoom(wire, { budgetTokens }),
    )!;
    assert.ok(again.load.includes("mcp__mix__t6"), again.answer);

    // A nearly full chat still gets the one tool it asked for, but no others.
    const long = [{ role: "user" as const, content: "x ".repeat(6000) }, { role: "assistant" as const, content: "ok" }, ...wire];
    const full = ask("mcp__wide__t2", search, long);
    assert.deepEqual(full.load, ["mcp__wide__t2"]);
    assert.ok(fitRequest(long, full.definitions, deferred, { budgetTokens }).fit.fits);

    // With no room even for that one, nothing is loaded and the model is told why.
    const huge = [{ role: "user" as const, content: "x ".repeat(11000) }];
    const none = ask("mcp__wide__t2", search, huge);
    assert.deepEqual(none.load, []);
    assert.deepEqual(none.definitions, search);
    assert.match(none.answer, /^Not loaded, because the context window has no room left for them: mcp__wide__t2\./);
  });

  test("loaded tools leave a request before the request is given up", () => {
    const { deferred, search } = planToolSearch(server("wide", 12, "d".repeat(3500)));
    const loaded = withLoadedTools(search, ["mcp__wide__t0", "mcp__wide__t1", "mcp__wide__t2"], deferred);
    const budgetTokens = contextBudget(8192, 4096);
    const roomy = fitRequest([{ role: "user", content: "hi" }], loaded, deferred, { budgetTokens });
    assert.equal(roomy.tools, loaded);
    const tight = fitRequest([{ role: "user", content: "x ".repeat(6500) }], loaded, deferred, { budgetTokens });
    assert.ok(tight.fit.fits);
    assert.equal(nameOf(tight.tools[0]), TOOL_SEARCH_NAME);
    assert.ok(tight.tools.length < loaded.length);
    // The newest stay longest.
    assert.deepEqual(tight.tools.slice(1).map(nameOf), loaded.slice(loaded.length - tight.tools.length + 1).map(nameOf));
    assert.ok(!fitRequest([{ role: "user", content: "x ".repeat(20000) }], loaded, deferred, { budgetTokens }).fit.fits);
  });

  test("unknown or missing names load nothing and list what exists", () => {
    const { deferred } = planToolSearch(server("web", 12));
    for (const args of [{ names: ["calculate"] }, { names: [] }, {}, null, "names"]) {
      const result = answerToolSearch(call(TOOL_SEARCH_NAME, args), deferred, new Set([TOOL_SEARCH_NAME]), [])!;
      assert.deepEqual(result.load, []);
      assert.match(result.answer, /^No such tool\. Listed tools: mcp__web__t0, /);
    }
  });

  test("a listed tool called before it is loaded is loaded, never run; other calls pass through", () => {
    const { deferred } = planToolSearch(server("web", 12));
    const early = answerToolSearch(call("mcp__web__t1", { a: "x" }), deferred, new Set([TOOL_SEARCH_NAME]), []);
    assert.equal(early?.load.length, 12);
    // Small models may write the call as text, for a tool they only saw listed.
    const written = extractLeakedReActToolCall('{"name":"mcp__web__t1","arguments":{"a":"x"}}', new Set([TOOL_SEARCH_NAME, ...deferred.keys()]));
    assert.equal(written?.function.name, "mcp__web__t1");
    assert.equal(answerToolSearch(call("mcp__web__t1"), deferred, new Set([TOOL_SEARCH_NAME, "mcp__web__t1"]), []), null);
    assert.equal(answerToolSearch(call("calculate"), deferred, new Set(["calculate"]), []), null);
    assert.equal(answerToolSearch(call("run_shell"), deferred, new Set(), []), null);
  });
});
