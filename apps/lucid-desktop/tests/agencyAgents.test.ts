import assert from "node:assert/strict";
import { describe, it } from "node:test";
import {
  applyDollarSelection,
  detectDollarToken,
  extractLeadingDollarAgent,
  findAgencyAgent,
  formatAgencySystemBlock,
  getAgencyCatalog,
  rankAgencyAgents,
} from "../src/lib/agencyAgents.ts";

describe("agencyAgents catalog and $ typeahead", () => {
  it("loads the pinned catalog with divisions, featured picks, and bounded prompts", () => {
    const cat = getAgencyCatalog();
    assert.equal(cat.source_repo, "msitarzewski/agency-agents");
    assert.equal(cat.license, "MIT");
    assert.equal(cat.agent_count, cat.agents.length);
    assert.ok(cat.agents.length >= 200);
    assert.ok(cat.divisions.length >= 15);
    for (const a of cat.agents) {
      assert.ok(a.prompt.length >= 100, `prompt too short on ${a.slug}`);
      assert.ok(a.prompt.length <= 1200, `prompt too long on ${a.slug}`);
    }
    assert.equal(findAgencyAgent("code-reviewer")?.name, "Code Reviewer");
    assert.equal(findAgencyAgent("product-manager")?.name, "Product Manager");
    assert.equal(findAgencyAgent("nonexistent-agent"), null);
  });

  it("detects $ tokens while ignoring currency and mid-word $", () => {
    assert.deepEqual(detectDollarToken("$", 1), { start: 0, end: 1, query: "" });
    assert.deepEqual(detectDollarToken("$code", 5), { start: 0, end: 5, query: "code" });
    assert.deepEqual(detectDollarToken("please ask $ux-arch", 19), {
      start: 11,
      end: 19,
      query: "ux-arch",
    });
    assert.equal(detectDollarToken("costs $100", 10), null);
    assert.equal(detectDollarToken("$50", 3), null);
    assert.equal(detectDollarToken("foo$bar", 7), null);
    assert.equal(detectDollarToken("hello world", 11), null);
  });

  it("ranks featured agents on empty query and prioritizes exact/prefix matches", () => {
    const bare = rankAgencyAgents("");
    assert.equal(bare.length, 10);
    assert.ok(bare.every((a) => a.featured));

    const rev = rankAgencyAgents("code-reviewer");
    assert.equal(rev[0]?.slug, "code-reviewer");

    const ux = rankAgencyAgents("ux");
    assert.ok(ux.some((a) => a.slug === "ux-architect"));
  });

  it("strips the $token cleanly and parses direct leading $slug prompts", () => {
    const span = detectDollarToken("check $code this diff", 11);
    assert.ok(span);
    assert.deepEqual(applyDollarSelection("check $code this diff", span), {
      nextText: "check this diff",
      nextCaret: 6,
    });

    const parsed = extractLeadingDollarAgent("$code-reviewer check my Rust handler");
    assert.equal(parsed?.agent.slug, "code-reviewer");
    assert.equal(parsed?.remainder, "check my Rust handler");

    const barePick = extractLeadingDollarAgent("$reality-checker");
    assert.equal(barePick?.agent.slug, "reality-checker");
    assert.equal(barePick?.remainder, "");

    assert.equal(extractLeadingDollarAgent("$100 budget"), null);
    assert.equal(extractLeadingDollarAgent("$not-a-real-slug hello"), null);
  });

  it("formats a bounded specialist system block", () => {
    const cr = findAgencyAgent("code-reviewer");
    assert.ok(cr);
    const block = formatAgencySystemBlock(cr);
    assert.ok(block.includes("[Active Specialist: Code Reviewer]"));
    assert.ok(block.includes("Stay in this specialist role."));
  });
});
