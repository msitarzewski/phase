<script lang="ts">
  import { onDestroy } from "svelte";
  import type { Chart as ChartInstance, ChartConfiguration, ChartType } from "chart.js";

  interface Props {
    code: string;
    highlightedHtml: string;
    closed: boolean;
    onCopy: (text: string, label: string) => Promise<void>;
  }

  const ALLOWED_CHART_TYPES = new Set<ChartType>([
    "line",
    "bar",
    "pie",
    "doughnut",
    "radar",
    "polarArea",
    "scatter",
    "bubble",
  ]);
  const MAX_DATASETS = 16;
  const MAX_POINTS_PER_DATASET = 500;
  const PALETTE = [
    "#0071e3",
    "#8b5cf6",
    "#10b981",
    "#f59e0b",
    "#ef4444",
    "#06b6d4",
    "#ec4899",
    "#6366f1",
  ];

  let { code, highlightedHtml, closed, onCopy }: Props = $props();
  let view = $state<"chart" | "source">("chart");
  let canvasEl: HTMLCanvasElement | undefined = $state(undefined);
  let runtimeError = $state<string | null>(null);
  let chartInstance: ChartInstance | null = null;
  let renderedKey = "";
  let renderedCanvas: HTMLCanvasElement | null = null;
  let renderSeq = 0;

  // Svelte 5 `$derived` deduplicates primitive string/boolean values by `===`,
  // so streaming tokens after a closed chart block never trigger re-parsing or
  // redrawing the existing Chart.js canvas.
  const chartSourceKey = $derived(closed ? code.trim() : "");
  const parsedChart = $derived.by(() => {
    if (!chartSourceKey) {
      return {
        config: null as ChartConfiguration | null,
        title: "chart",
        error: null as string | null,
      };
    }
    try {
      const parsed = parseChartConfig(chartSourceKey);
      return {
        config: parsed.config,
        title: parsed.title,
        error: null as string | null,
      };
    } catch (err) {
      return {
        config: null as ChartConfiguration | null,
        title: "chart",
        error: err instanceof Error ? err.message : "Could not parse chart JSON",
      };
    }
  });
  const hasValidChart = $derived(Boolean(parsedChart.config) && !runtimeError);
  const chartTitle = $derived(parsedChart.title);
  const renderError = $derived(parsedChart.error ?? runtimeError);

  function detectDarkTheme(): boolean {
    if (typeof document === "undefined") return true;
    const explicit = document.documentElement.dataset.theme;
    if (explicit === "dark") return true;
    if (explicit === "light") return false;
    return window.matchMedia?.("(prefers-color-scheme: dark)").matches ?? true;
  }

  function hexToRgba(hex: string, alpha: number): string {
    const clean = hex.replace("#", "");
    if (clean.length !== 6) return `rgba(0, 113, 227, ${alpha})`;
    const r = parseInt(clean.slice(0, 2), 16);
    const g = parseInt(clean.slice(2, 4), 16);
    const b = parseInt(clean.slice(4, 6), 16);
    return `rgba(${r}, ${g}, ${b}, ${alpha})`;
  }

  function stripUnsafeKeys(value: unknown, depth = 0): unknown {
    if (depth > 8 || value === null || value === undefined) return value;
    if (typeof value === "number" || typeof value === "boolean") return value;
    if (typeof value === "string") {
      // Never allow inline JS callback strings if a model emits them.
      if (/^\s*(function\s*\(|\([^)]*\)\s*=>)/i.test(value)) return undefined;
      return value.slice(0, 500);
    }
    if (Array.isArray(value)) {
      return value.slice(0, MAX_POINTS_PER_DATASET).map((item) => stripUnsafeKeys(item, depth + 1));
    }
    if (typeof value === "object") {
      const clean: Record<string, unknown> = {};
      for (const [key, val] of Object.entries(value as Record<string, unknown>)) {
        if (key === "__proto__" || key === "constructor" || key === "prototype") continue;
        if (key === "callback" || key === "onClick" || key === "onHover" || key === "external") {
          continue;
        }
        const sanitized = stripUnsafeKeys(val, depth + 1);
        if (sanitized !== undefined) clean[key] = sanitized;
      }
      return clean;
    }
    return undefined;
  }

  function parseChartConfig(raw: string): { config: ChartConfiguration; title: string } {
    // Tolerate a model wrapping JSON with trailing commas or JS-style comments?
    // Strict JSON first; strip single-line // comments only outside strings if needed.
    const parsed = JSON.parse(raw) as Record<string, unknown>;
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
      throw new Error("Chart specification must be a JSON object.");
    }
    const rawType = typeof parsed.type === "string" ? parsed.type.trim() : "";
    if (!ALLOWED_CHART_TYPES.has(rawType as ChartType)) {
      throw new Error(
        `Unsupported chart type "${rawType || "missing"}". Use line, bar, pie, doughnut, radar, polarArea, scatter, or bubble.`,
      );
    }
    const chartType = rawType as ChartType;
    const rawData = parsed.data as Record<string, unknown> | undefined;
    if (!rawData || typeof rawData !== "object" || !Array.isArray(rawData.datasets)) {
      throw new Error('Chart JSON must include "data.datasets" as an array.');
    }
    if (rawData.datasets.length === 0 || rawData.datasets.length > MAX_DATASETS) {
      throw new Error(`Chart must contain between 1 and ${MAX_DATASETS} datasets.`);
    }

    const dark = detectDarkTheme();
    const textColor = dark ? "#e5e7eb" : "#1d1d1f";
    const mutedColor = dark ? "rgba(229, 231, 235, 0.68)" : "rgba(29, 29, 31, 0.65)";
    const gridColor = dark ? "rgba(255, 255, 255, 0.08)" : "rgba(0, 0, 0, 0.07)";
    const isRadial =
      chartType === "pie" || chartType === "doughnut" || chartType === "polarArea";

    const cleanLabels = Array.isArray(rawData.labels)
      ? rawData.labels.slice(0, MAX_POINTS_PER_DATASET).map((l) => String(l))
      : undefined;

    const cleanDatasets = rawData.datasets.map((dsRaw, idx) => {
      const ds = (stripUnsafeKeys(dsRaw) as Record<string, unknown>) ?? {};
      const color = PALETTE[idx % PALETTE.length]!;
      const points = Array.isArray(ds.data) ? ds.data.slice(0, MAX_POINTS_PER_DATASET) : [];

      if (isRadial) {
        const sliceColors = points.map((_, i) => PALETTE[i % PALETTE.length]!);
        return {
          ...ds,
          data: points,
          backgroundColor: ds.backgroundColor ?? sliceColors.map((c) => hexToRgba(c, 0.85)),
          borderColor: ds.borderColor ?? (dark ? "#1c1c1e" : "#ffffff"),
          borderWidth: typeof ds.borderWidth === "number" ? ds.borderWidth : 2,
        };
      }

      const base: Record<string, unknown> = {
        ...ds,
        data: points,
        borderColor: ds.borderColor ?? color,
        backgroundColor:
          ds.backgroundColor ??
          (chartType === "line" ? hexToRgba(color, 0.14) : hexToRgba(color, 0.78)),
      };
      if (chartType === "line") {
        if (base.tension === undefined) base.tension = 0.28;
        if (base.borderWidth === undefined) base.borderWidth = 2.2;
        if (base.pointRadius === undefined) base.pointRadius = points.length > 30 ? 0 : 3;
        if (base.pointHoverRadius === undefined) base.pointHoverRadius = 5;
      } else if (chartType === "bar") {
        if (base.borderRadius === undefined) base.borderRadius = 6;
        if (base.borderWidth === undefined) base.borderWidth = 0;
      }
      return base;
    });

    const userOptions =
      parsed.options && typeof parsed.options === "object"
        ? ((stripUnsafeKeys(parsed.options) as Record<string, unknown>) ?? {})
        : {};
    const userPlugins =
      userOptions.plugins && typeof userOptions.plugins === "object"
        ? (userOptions.plugins as Record<string, unknown>)
        : {};
    const userTitle =
      userPlugins.title && typeof userPlugins.title === "object"
        ? (userPlugins.title as Record<string, unknown>)
        : null;
    const resolvedTitle =
      typeof userTitle?.text === "string" && userTitle.text.trim()
        ? userTitle.text.trim()
        : typeof parsed.title === "string" && parsed.title.trim()
          ? parsed.title.trim()
          : "";

    const userScales =
      userOptions.scales && typeof userOptions.scales === "object"
        ? (userOptions.scales as Record<string, Record<string, unknown>>)
        : {};

    const mergedOptions: Record<string, unknown> = {
      ...userOptions,
      responsive: true,
      maintainAspectRatio: false,
      animation: { duration: 280 },
      interaction: { mode: isRadial ? "nearest" : "index", intersect: false },
      plugins: {
        ...userPlugins,
        legend: {
          display: true,
          position: "top",
          ...(typeof userPlugins.legend === "object" && userPlugins.legend ? userPlugins.legend : {}),
          labels: {
            color: textColor,
            usePointStyle: true,
            boxWidth: 8,
            padding: 14,
            font: { size: 12, weight: 500 },
          },
        },
        title: resolvedTitle
          ? {
              display: true,
              text: resolvedTitle,
              color: textColor,
              align: "start",
              padding: { bottom: 14 },
              font: { size: 14, weight: 600 },
            }
          : { display: false },
        tooltip: {
          backgroundColor: dark ? "rgba(24, 24, 28, 0.94)" : "rgba(255, 255, 255, 0.96)",
          titleColor: textColor,
          bodyColor: textColor,
          borderColor: dark ? "rgba(255,255,255,0.14)" : "rgba(0,0,0,0.12)",
          borderWidth: 1,
          padding: 10,
          cornerRadius: 8,
        },
      },
    };

    if (!isRadial && chartType !== "radar") {
      mergedOptions.scales = {
        ...userScales,
        x: {
          ...(userScales.x ?? {}),
          grid: { color: gridColor, ...(typeof userScales.x?.grid === "object" ? userScales.x.grid : {}) },
          ticks: { color: mutedColor, ...(typeof userScales.x?.ticks === "object" ? userScales.x.ticks : {}) },
          border: { color: gridColor },
        },
        y: {
          ...(userScales.y ?? {}),
          grid: { color: gridColor, ...(typeof userScales.y?.grid === "object" ? userScales.y.grid : {}) },
          ticks: { color: mutedColor, ...(typeof userScales.y?.ticks === "object" ? userScales.y.ticks : {}) },
          border: { color: gridColor },
        },
      };
    } else if (chartType === "radar") {
      mergedOptions.scales = {
        r: {
          ...(userScales.r ?? {}),
          grid: { color: gridColor },
          angleLines: { color: gridColor },
          pointLabels: { color: textColor, font: { size: 11.5 } },
          ticks: { color: mutedColor, backdropColor: "transparent" },
        },
      };
    }

    return {
      config: {
        type: chartType,
        data: {
          labels: cleanLabels,
          datasets: cleanDatasets as unknown as ChartConfiguration["data"]["datasets"],
        },
        options: mergedOptions as ChartConfiguration["options"],
      },
      title: resolvedTitle || `${chartType}-chart`,
    };
  }

  function destroyChart() {
    if (chartInstance) {
      chartInstance.destroy();
      chartInstance = null;
    }
    renderedKey = "";
    renderedCanvas = null;
  }

  function exportPng() {
    if (!canvasEl) return;
    const url = canvasEl.toDataURL("image/png");
    const link = document.createElement("a");
    const safeName = chartTitle
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-|-$/g, "")
      .slice(0, 48);
    link.download = `${safeName || "lucid-chart"}.png`;
    link.href = url;
    link.click();
  }

  $effect(() => {
    const key = chartSourceKey;
    const config = parsedChart.config;
    const currentView = view;
    const canvas = canvasEl;

    if (!key || !config || currentView !== "chart" || !canvas) {
      destroyChart();
      if (!key) runtimeError = null;
      return;
    }

    // Already rendered this exact chart into this exact canvas — do not
    // destroy or re-animate it when subsequent text streams in below.
    if (chartInstance && renderedKey === key && renderedCanvas === canvas) {
      return;
    }

    runtimeError = null;
    const seq = ++renderSeq;

    void (async () => {
      try {
        const mod = await import("chart.js/auto");
        if (seq !== renderSeq || !canvasEl || canvasEl !== canvas) return;
        const ChartCtor = mod.default;
        destroyChart();
        chartInstance = new ChartCtor(canvas, config);
        renderedKey = key;
        renderedCanvas = canvas;
      } catch (err) {
        if (seq !== renderSeq) return;
        destroyChart();
        runtimeError = err instanceof Error ? err.message : "Could not render chart";
      }
    })();
  });

  onDestroy(() => {
    renderSeq++;
    destroyChart();
  });
</script>

<div class="rich-block">
  <div class="rich-block-head">
    <span class="rich-lang">chart</span>
    <div class="rich-block-actions">
      {#if closed && hasValidChart}
        <button
          type="button"
          class="rich-btn"
          class:active={view === "chart"}
          onclick={() => (view = "chart")}
        >
          Chart
        </button>
        <button
          type="button"
          class="rich-btn"
          class:active={view === "source"}
          onclick={() => (view = "source")}
        >
          JSON
        </button>
        {#if view === "chart"}
          <button type="button" class="rich-btn" onclick={exportPng} title="Save chart as PNG">
            PNG
          </button>
        {/if}
      {/if}
      <button type="button" class="rich-btn" onclick={() => onCopy(code, "chart JSON")}>
        Copy
      </button>
    </div>
  </div>

  {#if closed && hasValidChart && view === "chart"}
    <div class="chart-canvas-wrap">
      <canvas bind:this={canvasEl} aria-label={chartTitle}></canvas>
    </div>
  {:else}
    <pre class="rich-pre"><code class="hljs">{@html highlightedHtml}</code></pre>
    {#if !closed}
      <div class="rich-block-note">Streaming chart…</div>
    {:else if renderError}
      <div class="rich-block-note">{renderError}</div>
    {/if}
  {/if}
</div>

<style>
  .rich-block {
    margin: 12px 0;
    border: 1px solid var(--border);
    border-radius: 12px;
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

  .chart-canvas-wrap {
    position: relative;
    height: 320px;
    padding: 16px 18px 14px;
    background: var(--bg-elevated);
  }

  .rich-pre {
    margin: 0;
    padding: 11px 13px;
    overflow-x: auto;
    font-size: 12.5px;
    line-height: 1.5;
    font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
    background: var(--bg-elevated);
  }

  .rich-block-note {
    padding: 6px 11px;
    font-size: 11.5px;
    color: var(--text-secondary);
    border-top: 1px solid var(--border);
    background: var(--bg-subtle);
  }
</style>
