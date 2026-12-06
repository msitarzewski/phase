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

const HTML_NAMESPACE = "http://www.w3.org/1999/xhtml";
const SVG_NAMESPACE = "http://www.w3.org/2000/svg";
const ACTIVE_TAGS = [
  "script", "iframe", "object", "embed", "form", "input", "button", "textarea",
  "select", "link", "meta", "base", "template", "noscript", "audio", "video",
  "source", "track", "animate", "animateMotion", "animateTransform", "set",
];

// Only self-contained raster images have a place in Markdown or previews.
// Other URL-bearing attributes, including candidate lists, are never needed
// for the safe rendering of prose or sandboxed diagrams.
const RASTER_DATA_URL = /^data:image\/(png|jpe?g|gif|webp);base64,([a-z0-9+/]+={0,2})$/i;

function isRasterDataUrl(value: string): boolean {
  const match = RASTER_DATA_URL.exec(value);
  if (!match || match[2].length % 4 !== 0) return false;
  // Verify the header too: do not admit mislabeled non-raster content.
  let header: string;
  try {
    header = atob(match[2].slice(0, 24));
  } catch {
    return false;
  }
  switch (match[1].toLowerCase()) {
    case "png": return header.startsWith("\x89PNG\r\n\x1a\n");
    case "jpg":
    case "jpeg": return header.startsWith("\xff\xd8\xff");
    case "gif": return header.startsWith("GIF87a") || header.startsWith("GIF89a");
    case "webp": return header.startsWith("RIFF") && header.slice(8, 12) === "WEBP";
    default: return false;
  }
}
const SVG_FRAGMENT = /^#[a-z0-9_.:-]+$/i;
const OTHER_URL_ATTRIBUTES = new Set([
  "srcset", "imagesrcset", "imagesizes", "poster", "background", "image", "cite",
  "action", "formaction", "ping", "longdesc", "usemap", "profile", "data",
  "manifest", "codebase", "archive", "classid", "icon", "xml:base", "base",
  "attributionsrc", "srcdoc", "lowsrc", "dynsrc",
]);

/** Only an explicit, absolute web or mail link may leave the app. */
export function safeProseHref(value: string): string | null {
  const href = value.trim();
  if (!/^(https?:\/\/|mailto:)/i.test(href) || /[\u0000-\u001f\u007f]/.test(href)) {
    return null;
  }
  try {
    const url = new URL(href);
    if (!["https:", "http:", "mailto:"].includes(url.protocol) || url.username || url.password) {
      return null;
    }
    return url.href;
  } catch {
    return null;
  }
}

type SanitizeMode = "prose" | "math" | "preview";

function makePurifier(mode: SanitizeMode) {
  // Separate instances prevent a preview's permissive style policy from
  // affecting a later prose sanitization.
  const purifier = DOMPurify();
  if (!purifier.isSupported) return purifier;
  purifier.addHook("afterSanitizeAttributes", (node) => {
    if (node.nodeType !== 1) return;
    const element = node as Element;
    const tag = element.localName.toLowerCase();
    const html = element.namespaceURI === HTML_NAMESPACE;
    const svg = element.namespaceURI === SVG_NAMESPACE;
    for (const attr of Array.from(element.attributes)) {
      const name = attr.name.toLowerCase();
      const local = attr.localName.toLowerCase();
      const value = attr.value.trim();
      if (local === "href" || name === "xlink:href") {
        const isOrdinaryAnchor = mode === "prose" && html && tag === "a"
          && name === "href" && attr.namespaceURI === null;
        if (isOrdinaryAnchor) {
          const href = safeProseHref(value);
          if (href) {
            attr.value = href;
            continue;
          }
        }
        // SVG structural references can only point inside this document.
        // SVG anchors are deliberately inert. SVG image URLs are raster data
        // only, including namespaced xlink:href.
        if (mode !== "prose" && svg && tag !== "a"
            && (tag === "image"
              ? mode === "preview" && isRasterDataUrl(value)
              : SVG_FRAGMENT.test(value))) {
          continue;
        }
        element.removeAttributeNode(attr);
      } else if (local === "src") {
        if (!(mode !== "math" && html && tag === "img" && name === "src"
              && attr.namespaceURI === null && isRasterDataUrl(value))) {
          element.removeAttributeNode(attr);
        }
      } else if (OTHER_URL_ATTRIBUTES.has(name) || OTHER_URL_ATTRIBUTES.has(local)) {
        element.removeAttributeNode(attr);
      }
    }
    if (mode === "prose" && html && tag === "a" && element.hasAttribute("href")) {
      element.setAttribute("target", "_blank");
      element.setAttribute("rel", "noopener noreferrer");
      element.setAttribute("referrerpolicy", "no-referrer");
    }
  });
  return purifier;
}

const prosePurifier = makePurifier("prose");
const mathPurifier = makePurifier("math");
const previewPurifier = makePurifier("preview");

const PROSE_CONFIG = {
  ALLOWED_TAGS: [
    "p", "br", "hr", "h1", "h2", "h3", "h4", "h5", "h6", "a", "img", "pre",
    "code", "blockquote", "table", "thead", "tbody", "tfoot", "tr", "td", "th",
    "ul", "ol", "li", "dl", "dt", "dd", "strong", "b", "em", "i", "del", "s",
    "sub", "sup", "mark", "kbd", "samp", "var", "span", "div", "details", "summary",
    "u", "small", "abbr",
  ],
  ALLOWED_ATTR: ["href", "src", "alt", "title", "colspan", "rowspan", "scope",
    "start", "reversed", "value", "open", "align"],
  FORBID_TAGS: [...ACTIVE_TAGS, "style", "svg", "math"],
  FORBID_ATTR: ["style", "class", "id", "name", "srcset", "target", "rel", "download"],
  ALLOW_DATA_ATTR: false,
};

const MATH_CONFIG = {
  USE_PROFILES: { html: true, mathMl: true, svg: true },
  FORBID_TAGS: [...ACTIVE_TAGS, "style"],
  FORBID_ATTR: ["id", "name", "srcset", "target", "rel", "download"],
  ALLOW_DATA_ATTR: false,
};

const PREVIEW_CONFIG = {
  USE_PROFILES: { html: true, mathMl: true, svg: true, svgFilters: true },
  FORBID_TAGS: ACTIVE_TAGS,
  FORBID_ATTR: ["target", "download", "srcset", "formaction", "autofocus", "autoplay"],
  ADD_TAGS: ["foreignObject", "style"],
  HTML_INTEGRATION_POINTS: { foreignobject: true },
  ALLOW_DATA_ATTR: false,
};

export function sanitizeHtml(rawHtml: string): string {
  return prosePurifier.isSupported ? prosePurifier.sanitize(rawHtml, PROSE_CONFIG) : "";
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
      maxSize: 20,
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
  // Avoid colliding with literal markers already present in model text.
  let marker = "\uE000LUCID";
  while (source.includes(marker)) marker += "_";
  const stash = (rendered: string): string => {
    const idx = placeholders.length;
    placeholders.push(rendered);
    return `${marker}PH${idx}\uE001`;
  };

  // 1. Protect inline code spans (`...` or ``...``).
  const codeSpans: string[] = [];
  let text = source.replace(/(`+)([\s\S]*?)\1/g, (match) => {
    const idx = codeSpans.length;
    codeSpans.push(match);
    return `${marker}CODE${idx}\uE001`;
  });

  // 2. Display math: $$...$$ (single or multi-line) and \[...\]
  text = text.replace(/\$\$([\s\S]+?)\$\$/g, (_m, expr: string) =>
    stash(`<span class="katex-block">${renderKatex(expr, true)}</span>`),
  );
  text = text.replace(/\\\[([\s\S]+?)\\\]/g, (_m, expr: string) =>
    stash(`<span class="katex-block">${renderKatex(expr, true)}</span>`),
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
  text = text.replace(new RegExp(`${marker}CODE(\\d+)\uE001`, "g"), (_m, idx: string) =>
    codeSpans[Number(idx)] ?? "",
  );

  // 5. Sanitize ALL model-provided Markdown/HTML before introducing math.
  // Never restore a placeholder inside an attribute or markup string.
  const html = marked.parse(text, { async: false }) as string;
  if (!prosePurifier.isSupported || !mathPurifier.isSupported) return "";
  const fragment = prosePurifier.sanitize(html, { ...PROSE_CONFIG, RETURN_DOM_FRAGMENT: true });
  if (!fragment) return "";

  const walker = document.createTreeWalker(fragment, NodeFilter.SHOW_TEXT);
  const textNodes: Text[] = [];
  for (let node = walker.nextNode(); node; node = walker.nextNode()) {
    textNodes.push(node as Text);
  }
  const pattern = new RegExp(`${marker}PH(\\d+)\uE001`, "g");
  for (const node of textNodes) {
    if (node.parentElement?.closest("pre,code")) continue;
    const matches = Array.from(node.data.matchAll(pattern));
    if (!matches.length) continue;
    const replacement = document.createDocumentFragment();
    let cursor = 0;
    for (const match of matches) {
      const index = match.index!;
      replacement.append(document.createTextNode(node.data.slice(cursor, index)));
      const rendered = placeholders[Number(match[1])];
      // This separate policy permits inline styles only on KaTeX's own
      // trust:false output, never on a model-provided DOM node.
      const math = rendered === undefined ? null :
        mathPurifier.sanitize(rendered, { ...MATH_CONFIG, RETURN_DOM_FRAGMENT: true });
      if (math) replacement.append(math);
      else replacement.append(document.createTextNode(match[0]));
      cursor = index + match[0].length;
    }
    replacement.append(document.createTextNode(node.data.slice(cursor)));
    node.replaceWith(replacement);
  }

  const container = document.createElement("template");
  container.content.append(fragment);
  return container.innerHTML;
}

/**
 * Construct our own air-gapped document for <iframe sandbox="">. Never
 * interpolate a model-provided document/head or use Mermaid's wrapper iframe.
 */
export function buildSandboxedPreviewDoc(
  code: string,
  lang: "html" | "svg",
  dark = false,
): string {
  const csp = "default-src 'none'; script-src 'none'; style-src 'unsafe-inline'; " +
    "img-src data:; font-src 'none'; connect-src 'none'; media-src 'none'; " +
    "frame-src 'none'; object-src 'none'; base-uri 'none'; form-action 'none';";
  const palette = dark ? "color:#eeeeee;background:#202124;" : "color:#1d1d1f;background:#ffffff;";
  const baseStyle =
    "html,body{margin:0;padding:14px;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',system-ui,sans-serif;" +
    palette + "line-height:1.5;box-sizing:border-box;}*,*::before,*::after{box-sizing:border-box;}" +
    "svg{max-width:100%;height:auto;display:block;margin:0 auto;}" +
    (lang === "svg" ? "body{overflow-wrap:anywhere;}" : "");

  const doc = previewPurifier.isSupported
    ? previewPurifier.sanitize(code, { ...PREVIEW_CONFIG, WHOLE_DOCUMENT: true, RETURN_DOM: true })
    : null;
  // Copy only sanitized style elements from the head; ignore all other
  // document-level metadata and navigation settings supplied by the model.
  const styles = Array.from(doc?.querySelector("head")?.querySelectorAll("style") ?? [])
    .map((style) => style.outerHTML).join("");
  const body = doc?.querySelector("body")?.outerHTML ?? "<body></body>";
  return `<!doctype html><html><head><meta charset="utf-8"><meta http-equiv="Content-Security-Policy" content="${csp}"><meta name="referrer" content="no-referrer"><style>${baseStyle}</style>${styles}</head>${body}</html>`;
}

/**
 * Mermaid's sandbox renderer returns a base64 document inside its own
 * iframe wrapper. Extract it inertly, discard the wrapper (and its sandbox
 * permissions), then apply our stricter sanitizer and document policy.
 */
export function buildSandboxedMermaidDoc(rendered: string, dark: boolean): string {
  const template = document.createElement("template");
  template.innerHTML = rendered;
  const frame = template.content.firstElementChild;
  const prefix = "data:text/html;charset=UTF-8;base64,";
  const src = frame?.getAttribute("src");
  if (frame?.localName !== "iframe" || !src?.startsWith(prefix)) {
    throw new Error("Mermaid did not return a sandboxed diagram");
  }
  const bytes = Uint8Array.from(atob(src.slice(prefix.length)), (ch) => ch.charCodeAt(0));
  const decoded = new TextDecoder("utf-8", { fatal: true }).decode(bytes);
  return buildSandboxedPreviewDoc(decoded, "svg", dark);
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
