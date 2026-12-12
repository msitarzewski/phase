import rawCatalog from "./generated/agencyAgents.json" with { type: "json" };

export interface AgencyDivision {
  id: string;
  label: string;
  color: string;
}

export interface AgencyAgent {
  slug: string;
  name: string;
  division: string;
  description: string;
  vibe: string;
  prompt: string;
  featured?: boolean;
}

export interface AgencyCatalog {
  schema: number;
  source_repo: string;
  source_url: string;
  source_commit: string;
  license: string;
  agent_count: number;
  divisions: AgencyDivision[];
  agents: AgencyAgent[];
}

export interface DollarToken {
  start: number;
  end: number;
  query: string;
}

const catalog: AgencyCatalog = rawCatalog as AgencyCatalog;
const agentBySlug = new Map<string, AgencyAgent>(catalog.agents.map((a) => [a.slug, a]));
const divisionById = new Map<string, AgencyDivision>(catalog.divisions.map((d) => [d.id, d]));

export function getAgencyCatalog(): AgencyCatalog {
  return catalog;
}

export function findAgencyAgent(slug: string | null | undefined): AgencyAgent | null {
  if (!slug) return null;
  return agentBySlug.get(slug.trim().toLowerCase()) ?? null;
}

export function getDivisionMeta(divisionId: string): AgencyDivision | null {
  return divisionById.get(divisionId) ?? null;
}

/**
 * Detects an active `$query` token immediately before `caret`.
 * - Ignores currency/numbers (`$100`, `$5.50`).
 * - Ignores mid-word `$` (`foo$bar`).
 * - Matches bare `$` (at start or after whitespace) so the user immediately sees
 *   curated featured specialists.
 */
export function detectDollarToken(text: string, caret: number): DollarToken | null {
  if (caret < 0 || caret > text.length) return null;
  let i = caret;
  while (i > 0 && !/\s/.test(text[i - 1]!)) i -= 1;
  const token = text.slice(i, caret);
  if (!token.startsWith("$")) return null;
  const query = token.slice(1);
  if (query.length > 0 && !/^[a-zA-Z][a-zA-Z0-9_-]*$/.test(query)) return null;
  return { start: i, end: caret, query: query.toLowerCase() };
}

export function rankAgencyAgents(query: string, limit = 14): AgencyAgent[] {
  const q = query.trim().toLowerCase();
  if (!q) {
    const featured = catalog.agents.filter((a) => a.featured);
    return (featured.length > 0 ? featured : catalog.agents).slice(0, Math.min(limit, 10));
  }
  const scored: Array<[number, AgencyAgent]> = [];
  for (const agent of catalog.agents) {
    const slug = agent.slug.toLowerCase();
    const name = agent.name.toLowerCase();
    const divLabel = (divisionById.get(agent.division)?.label ?? agent.division).toLowerCase();
    const desc = `${agent.vibe} ${agent.description}`.toLowerCase();
    let score = 0;
    if (slug === q) score = 1000;
    else if (slug.startsWith(q)) score = 700;
    else if (name.startsWith(q)) score = 650;
    else if (slug.includes(`-${q}`) || name.includes(` ${q}`)) score = 500;
    else if (slug.includes(q) || name.includes(q)) score = 350;
    else if (divLabel.startsWith(q)) score = 250;
    else if (divLabel.includes(q) || desc.includes(q)) score = 120;
    if (score > 0) {
      if (agent.featured) score += 15;
      scored.push([score, agent]);
    }
  }
  scored.sort((a, b) => b[0] - a[0] || a[1].slug.localeCompare(b[1].slug));
  return scored.slice(0, limit).map((pair) => pair[1]);
}

export function applyDollarSelection(
  text: string,
  span: DollarToken,
): { nextText: string; nextCaret: number } {
  const before = text.slice(0, span.start);
  const after = text.slice(span.end);
  const joined = before.endsWith(" ") && after.startsWith(" ") ? before + after.slice(1) : before + after;
  const trimmed = joined.replace(/^\s+/, "");
  const nextCaret = Math.min(trimmed.length, span.start);
  return { nextText: trimmed, nextCaret };
}

export function extractLeadingDollarAgent(
  raw: string,
): { agent: AgencyAgent; remainder: string } | null {
  const trimmed = raw.trim();
  if (!trimmed.startsWith("$")) return null;
  const match = trimmed.match(/^\$([a-zA-Z][a-zA-Z0-9_-]*)(?:\s+([\s\S]*))?$/);
  if (!match) return null;
  const agent = findAgencyAgent(match[1]);
  if (!agent) return null;
  return { agent, remainder: (match[2] ?? "").trim() };
}

export function formatAgencySystemBlock(agent: AgencyAgent): string {
  return `[Active Specialist: ${agent.name}]\n${agent.prompt}`;
}
