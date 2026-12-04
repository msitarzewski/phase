<script lang="ts">
  import { sanitizeMermaidSvg } from "./markdown";

  interface Props {
    code: string;
    highlightedHtml: string;
    closed: boolean;
    onCopy: (text: string, label: string) => Promise<void>;
  }

  let { code, highlightedHtml, closed, onCopy }: Props = $props();
  let view = $state<"diagram" | "source">("diagram");
  let svg = $state<string | null>(null);
  let renderError = $state<string | null>(null);
  let renderedKey = "";
  let renderSeq = 0;

  const diagramKey = $derived(closed ? code.trim() : "");

  function detectDarkTheme(): boolean {
    if (typeof document === "undefined") return true;
    const explicit = document.documentElement.dataset.theme;
    if (explicit === "dark") return true;
    if (explicit === "light") return false;
    return window.matchMedia?.("(prefers-color-scheme: dark)").matches ?? true;
  }

  $effect(() => {
    const diagramCode = diagramKey;
    if (!diagramCode) {
      svg = null;
      renderError = null;
      renderedKey = "";
      return;
    }
    if (renderedKey === diagramCode && svg) {
      return;
    }

    const seq = ++renderSeq;
    let cancelled = false;

    void (async () => {
      try {
        const mod = await import("mermaid");
        const mermaid = mod.default;
        mermaid.initialize({
          startOnLoad: false,
          securityLevel: "strict",
          theme: detectDarkTheme() ? "dark" : "default",
          suppressErrorRendering: true,
        });
        const id = `lucid-mmd-${seq}-${Math.random().toString(36).slice(2, 8)}`;
        const result = await mermaid.render(id, diagramCode);
        if (cancelled || seq !== renderSeq) return;
        svg = sanitizeMermaidSvg(result.svg);
        renderedKey = diagramCode;
        renderError = null;
      } catch (err) {
        if (cancelled || seq !== renderSeq) return;
        svg = null;
        renderedKey = "";
        renderError = err instanceof Error ? err.message : "Could not render Mermaid diagram";
      }
    })();

    return () => {
      cancelled = true;
    };
  });
</script>

<div class="rich-block">
  <div class="rich-block-head">
    <span class="rich-lang">mermaid</span>
    <div class="rich-block-actions">
      {#if closed && svg}
        <button
          class="rich-btn"
          class:active={view === "diagram"}
          onclick={() => (view = "diagram")}
        >
          Diagram
        </button>
        <button
          class="rich-btn"
          class:active={view === "source"}
          onclick={() => (view = "source")}
        >
          Source
        </button>
      {/if}
      <button class="rich-btn" onclick={() => onCopy(code, "mermaid diagram")}>Copy</button>
    </div>
  </div>

  {#if closed && svg && view === "diagram"}
    <div class="mermaid-canvas">{@html svg}</div>
  {:else}
    <pre class="rich-pre"><code class="hljs">{@html highlightedHtml}</code></pre>
    {#if !closed}
      <div class="rich-block-note">Streaming diagram…</div>
    {:else if renderError}
      <div class="rich-block-note">{renderError}</div>
    {/if}
  {/if}
</div>

<style>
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

  .mermaid-canvas {
    padding: 14px;
    overflow-x: auto;
    display: flex;
    justify-content: center;
    background: var(--bg-elevated);
  }

  .mermaid-canvas :global(svg) {
    max-width: 100%;
    height: auto;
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
</style>
