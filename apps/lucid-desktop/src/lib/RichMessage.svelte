<script lang="ts">
  import "katex/dist/katex.min.css";
  import { isTauri } from "@tauri-apps/api/core";
  import { openUrl } from "@tauri-apps/plugin-opener";
  import ChartBlock from "./ChartBlock.svelte";
  import { parseRichMessage, safeProseHref } from "./markdown";
  import MermaidBlock from "./MermaidBlock.svelte";

  interface Props {
    content: string;
    streaming?: boolean;
    onCopy: (text: string, label: string) => Promise<void>;
  }

  let { content, streaming = false, onCopy }: Props = $props();
  let segments = $derived(parseRichMessage(content));
  let htmlBlockModes = $state<Record<number, "preview" | "code">>({});
  let blockedLink = $state<string | null>(null);

  function htmlMode(idx: number, closed: boolean): "preview" | "code" {
    if (!closed) return "code";
    return htmlBlockModes[idx] ?? "preview";
  }

  function setHtmlMode(idx: number, mode: "preview" | "code") {
    htmlBlockModes = { ...htmlBlockModes, [idx]: mode };
  }
  // Delegate clicks from sanitized @html anchors without allowing the
  // webview to navigate or forward an arbitrary scheme to the OS.
  function safeMarkdownLinks(node: HTMLElement) {
    const onClick = (event: MouseEvent) => {
      const target = event.target;
      if (!(target instanceof Element)) return;
      const anchor = target.closest("a");
      if (!anchor || !node.contains(anchor)) return;
      event.preventDefault();
      if (!event.isTrusted || (event.button !== 0 && event.button !== 1)) return;
      const href = safeProseHref(anchor.getAttribute("href") ?? "");
      if (!href) return;
      blockedLink = null;
      if (isTauri()) {
        // Respect the native opener scope. Never bypass a denied permission
        // with a new webview/navigation fallback; offer explicit copying.
        void openUrl(href).catch(() => { blockedLink = href; });
      } else {
        window.open(href, "_blank", "noopener,noreferrer");
      }
    };
    node.addEventListener("click", onClick);
    node.addEventListener("auxclick", onClick);
    return {
      destroy() {
        node.removeEventListener("click", onClick);
        node.removeEventListener("auxclick", onClick);
      },
    };
  }
</script>

<div class="rich-message">
  {#each segments as seg, idx (idx)}
    {#if seg.kind === "think"}
      <details class="think-block" open={!seg.closed && streaming}>
        <summary class="think-summary">
          {seg.closed ? "Thought process" : "Thinking…"}
        </summary>
        <div class="think-body">{seg.text}</div>
      </details>
    {:else if seg.kind === "markdown"}
      <div class="md-prose" use:safeMarkdownLinks>{@html seg.html}</div>
    {:else if seg.kind === "mermaid"}
      <MermaidBlock
        code={seg.code}
        highlightedHtml={seg.highlightedHtml}
        closed={seg.closed}
        {onCopy}
      />
    {:else if seg.kind === "chart"}
      <ChartBlock
        code={seg.code}
        highlightedHtml={seg.highlightedHtml}
        closed={seg.closed}
        {onCopy}
      />
    {:else if seg.kind === "html"}
      {@const mode = htmlMode(idx, seg.closed)}
      <div class="rich-block">
        <div class="rich-block-head">
          <span class="rich-lang">{seg.lang} · sandboxed</span>
          <div class="rich-block-actions">
            {#if seg.closed}
              <button
                class="rich-btn"
                class:active={mode === "preview"}
                onclick={() => setHtmlMode(idx, "preview")}
              >
                Preview
              </button>
              <button
                class="rich-btn"
                class:active={mode === "code"}
                onclick={() => setHtmlMode(idx, "code")}
              >
                Code
              </button>
            {/if}
            <button class="rich-btn" onclick={() => onCopy(seg.code, `${seg.lang} snippet`)}>
              Copy
            </button>
          </div>
        </div>
        {#if mode === "preview" && seg.closed}
          <iframe
            class="html-preview"
            sandbox=""
            referrerpolicy="no-referrer"
            title={`Sandboxed ${seg.lang.toUpperCase()} preview`}
            srcdoc={seg.srcdoc}
          ></iframe>
        {:else}
          <pre class="rich-pre"><code class="hljs">{@html seg.highlightedHtml}</code></pre>
          {#if !seg.closed}
            <div class="rich-block-note">Streaming {seg.lang}…</div>
          {/if}
        {/if}
      </div>
    {:else if seg.kind === "code"}
      <div class="rich-block">
        <div class="rich-block-head">
          <span class="rich-lang">{seg.lang}</span>
          <div class="rich-block-actions">
            <button class="rich-btn" onclick={() => onCopy(seg.code, `${seg.lang} code`)}>
              Copy
            </button>
          </div>
        </div>
        <pre class="rich-pre"><code class="hljs">{@html seg.highlightedHtml}</code></pre>
      </div>
    {/if}
  {/each}
  {#if blockedLink}
    <div class="link-notice" role="status">
      This link could not be opened by the app's URL policy.
      <button class="rich-btn" onclick={() => blockedLink && onCopy(blockedLink, "link")}>Copy link</button>
      <button class="rich-btn" onclick={() => (blockedLink = null)}>Dismiss</button>
    </div>
  {/if}
</div>

<style>
  .rich-message {
    font-size: 14px;
    line-height: 1.55;
    overflow-wrap: anywhere;
  }

  .link-notice {
    margin-top: 8px;
    padding: 7px 9px;
    border: 1px solid var(--border);
    border-radius: 8px;
    color: var(--text-secondary);
    font-size: 12px;
  }

  .think-block {
    margin: 0 0 10px;
    border: 1px solid var(--border);
    border-radius: 10px;
    background: var(--bg-elevated);
    overflow: hidden;
  }

  .think-summary {
    padding: 7px 11px;
    font-size: 12px;
    font-weight: 600;
    color: var(--text-secondary);
    cursor: pointer;
    user-select: none;
  }

  .think-summary:hover {
    color: var(--text);
  }

  .think-body {
    padding: 8px 12px 10px;
    border-top: 1px solid var(--border);
    font-size: 12.5px;
    line-height: 1.5;
    color: var(--text-secondary);
    white-space: pre-wrap;
  }

  .md-prose {
    font-size: 15px;
    line-height: 1.72;
    letter-spacing: -0.005em;
    color: var(--text);
    overflow-wrap: anywhere;
    font-feature-settings: "cv02", "cv03", "cv04", "cv11";
    -webkit-font-smoothing: antialiased;
  }

  .md-prose :global(*:first-child) {
    margin-top: 0;
  }

  .md-prose :global(*:last-child) {
    margin-bottom: 0;
  }

  .md-prose :global(p) {
    margin: 0.7em 0;
  }

  .md-prose :global(h1),
  .md-prose :global(h2),
  .md-prose :global(h3),
  .md-prose :global(h4) {
    margin: 1.15em 0 0.45em;
    line-height: 1.28;
    letter-spacing: -0.02em;
    font-weight: 650;
  }

  .md-prose :global(h1) {
    font-size: 1.4em;
  }

  .md-prose :global(h2) {
    font-size: 1.22em;
  }

  .md-prose :global(h3) {
    font-size: 1.08em;
  }

  .md-prose :global(ul),
  .md-prose :global(ol) {
    margin: 0.5em 0;
    padding-left: 1.5em;
  }

  .md-prose :global(li) {
    margin: 0.25em 0;
  }

  .md-prose :global(li > p) {
    margin: 0.2em 0;
  }

  .md-prose :global(blockquote) {
    margin: 0.7em 0;
    padding: 4px 12px;
    border-left: 3px solid var(--accent);
    color: var(--text-secondary);
    background: var(--bg-elevated);
    border-radius: 0 8px 8px 0;
  }

  .md-prose :global(hr) {
    border: 0;
    border-top: 1px solid var(--border);
    margin: 0.9em 0;
  }

  .md-prose :global(code) {
    padding: 0.12em 0.38em;
    border-radius: 5px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    font-size: 0.9em;
    font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
  }

  .md-prose :global(a) {
    color: var(--accent);
    text-decoration: underline;
    text-underline-offset: 2px;
  }

  .md-prose :global(table) {
    width: 100%;
    border-collapse: collapse;
    margin: 0.75em 0;
    font-size: 13px;
    display: block;
    overflow-x: auto;
  }

  .md-prose :global(th),
  .md-prose :global(td) {
    padding: 6px 10px;
    border: 1px solid var(--border);
    text-align: left;
  }

  .md-prose :global(th) {
    background: var(--bg-elevated);
    font-weight: 600;
  }

  .md-prose :global(.katex-block) {
    display: block;
    margin: 0.65em 0;
    overflow-x: auto;
    overflow-y: hidden;
    padding: 2px 0;
  }

  .md-prose :global(.katex-display) {
    margin: 0.2em 0;
  }

  .rich-block {
    margin: 10px 0;
    border: 1px solid var(--border);
    border-radius: 10px;
    overflow: hidden;
    background: var(--bg-elevated);
  }

  .rich-block-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 6px 10px;
    background: var(--bg-subtle);
    border-bottom: 1px solid var(--border);
  }

  .rich-lang {
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.04em;
    text-transform: uppercase;
    color: var(--text-secondary);
    font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
  }

  .rich-block-actions {
    display: flex;
    align-items: center;
    gap: 4px;
  }

  .rich-btn {
    padding: 2px 7px;
    font-size: 11px;
    border-radius: 6px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-secondary);
    cursor: pointer;
  }

  .rich-btn:hover {
    color: var(--text);
    background: var(--bg-hover);
  }

  .rich-btn.active {
    color: var(--text);
    background: var(--bg-elevated);
    border-color: var(--border);
  }

  .rich-pre {
    margin: 0;
    padding: 12px 14px;
    overflow-x: auto;
    font-size: 12.5px;
    line-height: 1.5;
    font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
  }

  .rich-block-note {
    padding: 5px 12px;
    font-size: 11px;
    color: var(--text-secondary);
    border-top: 1px solid var(--border);
    background: var(--bg-subtle);
  }

  .html-preview {
    display: block;
    width: 100%;
    min-height: 220px;
    border: 0;
    background: #ffffff;
  }

  /* Adaptive syntax highlighting tokens (light & dark) */
  :global(.hljs) {
    color: var(--text);
  }
  :global(.hljs-comment),
  :global(.hljs-quote) {
    color: var(--text-secondary);
    font-style: italic;
  }
  :global(.hljs-keyword),
  :global(.hljs-selector-tag),
  :global(.hljs-subst) {
    color: #c678dd;
    font-weight: 500;
  }
  :global(.hljs-string),
  :global(.hljs-doctag),
  :global(.hljs-regexp) {
    color: #2e8b57;
  }
  :global(.hljs-number),
  :global(.hljs-literal),
  :global(.hljs-variable),
  :global(.hljs-template-variable) {
    color: #d97706;
  }
  :global(.hljs-title),
  :global(.hljs-section),
  :global(.hljs-selector-id),
  :global(.hljs-function) {
    color: #0284c7;
  }
  :global(.hljs-type),
  :global(.hljs-class .hljs-title),
  :global(.hljs-built_in) {
    color: #7c3aed;
  }
  :global(.hljs-attr),
  :global(.hljs-attribute),
  :global(.hljs-tag),
  :global(.hljs-name) {
    color: #e06c75;
  }
  @media (prefers-color-scheme: dark) {
    :global(.hljs-string),
    :global(.hljs-doctag),
    :global(.hljs-regexp) {
      color: #98c379;
    }
    :global(.hljs-number),
    :global(.hljs-literal),
    :global(.hljs-variable),
    :global(.hljs-template-variable) {
      color: #e5c07b;
    }
    :global(.hljs-title),
    :global(.hljs-section),
    :global(.hljs-selector-id),
    :global(.hljs-function) {
      color: #61afef;
    }
    :global(.hljs-type),
    :global(.hljs-class .hljs-title),
    :global(.hljs-built_in) {
      color: #c678dd;
    }
  }
</style>
