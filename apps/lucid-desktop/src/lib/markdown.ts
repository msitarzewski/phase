import DOMPurify from "dompurify";
import hljs from "highlight.js/lib/common";
import katex from "katex";
import { Marked } from "marked";

export type RichSegment =
  | { kind: "think"; text: string; closed: boolean }
  | { kind: "markdown"; html: string }
  | { kind: "code"; lang: string; code: string; highlightedHtml: string; closed: boolean }
  | { kind: "mermaid"; code: string; highlightedHtml: string; closed: boolean }
  | { kind: "chart"; code: string; highlightedHtml: string; closed: boolean }
  | {
      kind: "html";
      lang: "html" | "svg";
      code: string;
      highlightedHtml: string;
      srcdoc: string;
      closed: boolean;
    };

const marked = new Marked({
  gfm: true,
  breaks: true,
});

// Ensure all sanitized links open safely and never use dangerous protocols,
// and strip any CSS url(...) / expression(...) inside inline styles so KaTeX
// positioning works with zero risk of external network fetches.
let purifyConfigured = false;

function ensurePurifyConfigured() {
  if (purifyConfigured) return;
  purifyConfigured = true;
  DOMPurify.addHook("afterSanitizeAttributes", (node) => {
    if (node instanceof Element) {
      if (node.tagName === "A") {
        const href = node.getAttribute("href") ?? "";
        if (!/^(https?:|mailto:|#)/i.test(href.trim())) {
          node.removeAttribute("href");
        } else {
          node.setAttribute("target", "_blank");
          node.setAttribute("rel", "noopener noreferrer");
        }
      }
      if (node.tagName === "IMG") {
        const src = node.getAttribute("src") ?? "";
        if (!/^data:image\/(png|jpeg|jpg|gif|webp|svg\+xml);/i.test(src.trim())) {
          node.removeAttribute("src");
        }
      }
      const style = node.getAttribute("style");
      if (style && /(?:url\s*\(|expression\s*\(|@import)/i.test(style)) {
        node.removeAttribute("style");
      }
    }
  });
}

const PURIFY_CONFIG = {
  USE_PROFILES: { html: true, mathMl: true, svg: true },
  FORBID_TAGS: ["script", "style", "iframe", "object", "embed", "form", "input", "button", "textarea", "select"],
  FORBID_ATTR: ["onerror", "onload", "onclick", "onmouseover", "onfocus", "onblur"],
  ADD_ATTR: ["target", "rel", "aria-hidden"],
};

export function sanitizeHtml(rawHtml: string): string {
  ensurePurifyConfigured();
  return DOMPurify.sanitize(rawHtml, PURIFY_CONFIG);
}

export function sanitizeMermaidSvg(svg: string): string {
  ensurePurifyConfigured();
  return DOMPurify.sanitize(svg, {
    USE_PROFILES: { svg: true, svgFilters: true, html: true },
    FORBID_TAGS: ["script", "iframe", "object", "embed", "form", "input"],
    FORBID_ATTR: ["onerror", "onload", "onclick", "onmouseover"],
    ADD_TAGS: ["foreignObject"],
  });
}

export function highlightCode(code: string, lang: string): string {
  const cleanLang = lang.trim().toLowerCase();
  try {
    if (cleanLang && hljs.getLanguage(cleanLang)) {
      return hljs.highlight(code, { language: cleanLang, ignoreIllegals: true }).value;
    }
    return hljs.highlightAuto(code).value;
  } catch {
    return escapeHtml(code);
  }
}

function escapeHtml(text: string): string {
  return text
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function renderKatex(expr: string, displayMode: boolean): string {
  try {
    return katex.renderToString(expr.trim(), {
      displayMode,
      throwOnError: false,
      strict: false,
      trust: false,
      output: "htmlAndMathml",
    });
  } catch {
    return `<code>${escapeHtml(expr)}</code>`;
  }
}

/**
 * Render Markdown + LaTeX math safely.
 * Inline code spans (`...`) are protected before math substitution so code
 * containing `$` or `\(` is never misread as LaTeX.
 */
function renderMarkdownWithMath(source: string): string {
  const placeholders: string[] = [];
  const stash = (rendered: string): string => {
    const idx = placeholders.length;
    placeholders.push(rendered);
    return `\uE000LUCIDPH${idx}\uE001`;
  };

  // 1. Protect inline code spans (`...` or ``...``).
  const codeSpans: string[] = [];
  let text = source.replace(/(`+)([\s\S]*?)\1/g, (match) => {
    const idx = codeSpans.length;
    codeSpans.push(match);
    return `\uE000LUCIDCODE${idx}\uE001`;
  });

  // 2. Display math: $$...$$ (single or multi-line) and \[...\]
  text = text.replace(/\$\$([\s\S]+?)\$\$/g, (_m, expr: string) =>
    stash(`<div class="katex-block">${renderKatex(expr, true)}</div>`),
  );
  text = text.replace(/\\\[([\s\S]+?)\\\]/g, (_m, expr: string) =>
    stash(`<div class="katex-block">${renderKatex(expr, true)}</div>`),
  );

  // 3. Inline math: \(...\) and $...$ (avoiding currency like "$5 and $10" and
  //    stock tickers like "($ANT) and ($NVDA)").
  text = text.replace(/\\\((.+?)\\\)/g, (_m, expr: string) => stash(renderKatex(expr, false)));
  text = text.replace(
    /(^|[^\\$])\$([^\s$](?:[^$\n]*?[^\s$])?)\$(?![0-9A-Za-z])/g,
    (full, prefix: string, expr: string) => {
      // Skip Markdown emphasis markers (`**`, `__`) accidentally spanned across two `$` signs.
      if (/\*\*|__/.test(expr)) {
        return full;
      }
      // Skip obvious currency spans like "$5 and $10" without LaTeX commands/operators.
      if (/^\d[\d,.]*\s+[a-zA-Z]/.test(expr) && !/[\\^_{}=+\-*/<>]/.test(expr)) {
        return full;
      }
      // Skip spans with unbalanced parentheses (e.g. "$ANT) and ($NVDA" or prose between `$`).
      let parenDepth = 0;
      for (const ch of expr) {
        if (ch === "(") parenDepth += 1;
        else if (ch === ")") parenDepth -= 1;
        if (parenDepth < 0) return full;
      }
      if (parenDepth !== 0) {
        return full;
      }
      return `${prefix}${stash(renderKatex(expr, false))}`;
    },
  );

  // 4. Restore inline code spans so Marked renders them normally.
  text = text.replace(/\uE000LUCIDCODE(\d+)\uE001/g, (_m, idx: string) => codeSpans[Number(idx)] ?? "");

  // 5. Render GFM Markdown.
  let html = marked.parse(text, { async: false }) as string;

  // 6. Restore rendered KaTeX placeholders and sanitize the final HTML.
  html = html.replace(/\uE000LUCIDPH(\d+)\uE001/g, (_m, idx: string) => placeholders[Number(idx)] ?? "");
  return sanitizeHtml(html);
}

/**
 * Wrap untrusted HTML or SVG in an air-gapped document for `<iframe sandbox="">`.
 * Scripts, external images, fonts, stylesheets, and forms are all blocked by
 * both the iframe's empty `sandbox` attribute and the embedded CSP meta tag.
 */
export function buildSandboxedPreviewDoc(code: string, lang: "html" | "svg"): string {
  const csp =
    "default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:;";
  const baseStyle =
    "html,body{margin:0;padding:14px;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',system-ui,sans-serif;color:#1d1d1f;background:#ffffff;line-height:1.5;box-sizing:border-box;}*,*::before,*::after{box-sizing:border-box;}svg{max-width:100%;height:auto;display:block;margin:0 auto;}";

  if (lang === "svg") {
    const cleanSvg = sanitizeMermaidSvg(code);
    return `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="${csp}"><style>${baseStyle}</style></head><body>${cleanSvg}</body></html>`;
  }

  // Strip any <script> tags even before sandboxed rendering as defense in depth.
  const stripped = code.replace(/<script\b[\s\S]*?<\/script>/gi, "");
  if (/<html[\s>]/i.test(stripped) && /<head[\s>]/i.test(stripped)) {
    return stripped.replace(
      /<head([^>]*)>/i,
      `<head$1><meta http-equiv="Content-Security-Policy" content="${csp}">`,
    );
  }
  return `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="${csp}"><style>${baseStyle}</style></head><body>${stripped}</body></html>`;
}

/**
 * Split top-level `<think>...</think>` blocks (including unclosed streaming
 * blocks) from the visible assistant reply.
 */
function splitThinkBlocks(raw: string): Array<{ kind: "think" | "body"; text: string; closed: boolean }> {
  const out: Array<{ kind: "think" | "body"; text: string; closed: boolean }> = [];
  const openTag = "<think>";
  const closeTag = "</think>";
  let cursor = 0;

  while (cursor < raw.length) {
    const start = raw.indexOf(openTag, cursor);
    if (start === -1) {
      const rest = raw.slice(cursor);
      if (rest.trim().length > 0) out.push({ kind: "body", text: rest, closed: true });
      break;
    }
    if (start > cursor) {
      const before = raw.slice(cursor, start);
      if (before.trim().length > 0) out.push({ kind: "body", text: before, closed: true });
    }
    const contentStart = start + openTag.length;
    const end = raw.indexOf(closeTag, contentStart);
    if (end === -1) {
      out.push({ kind: "think", text: raw.slice(contentStart), closed: false });
      break;
    }
    out.push({ kind: "think", text: raw.slice(contentStart, end), closed: true });
    cursor = end + closeTag.length;
  }

  return out;
}

/**
 * Parse a body markdown string into alternating Markdown prose and fenced code
 * / Mermaid / HTML preview blocks. Handles unclosed fences gracefully while
 * streaming.
 */
function parseBodySegments(body: string): RichSegment[] {
  const lines = body.split("\n");
  const segments: RichSegment[] = [];
  let mdBuffer: string[] = [];

  let inFence = false;
  let fenceChar = "`";
  let fenceLen = 3;
  let fenceLang = "";
  let fenceLines: string[] = [];

  const flushMarkdown = () => {
    const joined = mdBuffer.join("\n");
    mdBuffer = [];
    if (joined.trim().length > 0) {
      segments.push({ kind: "markdown", html: renderMarkdownWithMath(joined) });
    }
  };

  const flushFence = (closed: boolean) => {
    const code = fenceLines.join("\n");
    const lang = fenceLang.trim().toLowerCase();
    fenceLines = [];
    fenceLang = "";

    if (lang === "mermaid") {
      segments.push({
        kind: "mermaid",
        code,
        highlightedHtml: highlightCode(code, "plaintext"),
        closed,
      });
      return;
    }

    if (lang === "chart" || lang === "chartjs" || lang === "chart-js") {
      segments.push({
        kind: "chart",
        code,
        highlightedHtml: highlightCode(code, "json"),
        closed,
      });
      return;
    }

    if (lang === "html" || lang === "htm" || lang === "svg") {
      const normalized: "html" | "svg" = lang === "svg" ? "svg" : "html";
      segments.push({
        kind: "html",
        lang: normalized,
        code,
        highlightedHtml: highlightCode(code, "xml"),
        srcdoc: closed ? buildSandboxedPreviewDoc(code, normalized) : "",
        closed,
      });
      return;
    }

    segments.push({
      kind: "code",
      lang: lang || "text",
      code,
      highlightedHtml: highlightCode(code, lang),
      closed,
    });
  };

  for (const line of lines) {
    if (!inFence) {
      const openMatch = line.match(/^\s*(`{3,}|~{3,})([^\n]*)$/);
      if (openMatch) {
        flushMarkdown();
        inFence = true;
        fenceChar = openMatch[1]![0]!;
        fenceLen = openMatch[1]!.length;
        fenceLang = openMatch[2]!.trim().split(/\s+/)[0] ?? "";
        fenceLines = [];
        continue;
      }
      mdBuffer.push(line);
    } else {
      const closeRe = new RegExp(`^\\s*${fenceChar}{${fenceLen},}\\s*$`);
      if (closeRe.test(line)) {
        inFence = false;
        flushFence(true);
        continue;
      }
      fenceLines.push(line);
    }
  }

  if (inFence) {
    flushFence(false);
  } else {
    flushMarkdown();
  }

  return segments;
}

export function parseRichMessage(content: string): RichSegment[] {
  const parts = splitThinkBlocks(content);
  const segments: RichSegment[] = [];
  for (const part of parts) {
    if (part.kind === "think") {
      segments.push({ kind: "think", text: part.text.trim(), closed: part.closed });
    } else {
      segments.push(...parseBodySegments(part.text));
    }
  }
  return segments;
}
