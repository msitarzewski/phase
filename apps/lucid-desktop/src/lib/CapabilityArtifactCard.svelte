<script lang="ts">
  import { onDestroy } from "svelte";
  import {
    capabilityRouteLabel,
    capabilityVerificationLabel,
    displayProviderName,
    type CapabilityArtifact,
  } from "./chatClient";
  import {
    SVG_FRAME_ATTRIBUTES,
    artifactKind,
    buildSvgArtifactDoc,
    bytesMatchMime,
    decodeBase64,
    formatLatency,
    formatModelSize,
    glbPreviewGeometry,
    summarizeGlb,
    validateGlb,
    type GlbPreviewGeometry,
  } from "./capabilityArtifacts";
  import { formatBytes } from "./format";
  import RichMessage from "./RichMessage.svelte";

  interface Props {
    artifact: CapabilityArtifact;
    /** How the chat model refers to this artifact, e.g. `artifact-2`. */
    artifactRef?: string | null;
    onCopy: (text: string, label: string) => Promise<void>;
    onSave: (artifact: CapabilityArtifact) => Promise<void>;
    onExpandImage?: (dataUrl: string) => void;
  }

  let { artifact, artifactRef = null, onCopy, onSave, onExpandImage }: Props = $props();

  const TITLES: Record<string, string> = {
    "image.generate": "Image",
    "image.edit": "Edited Image",
    "image.svg": "Vector Image",
    "audio.speak": "Speech",
    "audio.transcribe": "Transcript",
    "text.translate": "Translation",
    "document.ocr": "Document Text",
    "image.describe": "Image Description",
    "mesh3d.generate": "3D Model",
    "video.generate": "Video",
    "music.generate": "Music",
  };

  const kind = $derived(artifactKind(artifact.output_mime));
  const title = $derived(TITLES[artifact.capability_id] ?? artifact.capability_id);

  /** Decoded and re-checked bytes for binary artifacts; null on failure. */
  const bytes = $derived.by<Uint8Array | null>(() => {
    if (kind === null || kind === "text" || !artifact.output_base64) return null;
    try {
      const decoded = decodeBase64(artifact.output_base64);
      return bytesMatchMime(artifact.output_mime, decoded) ? decoded : null;
    } catch {
      return null;
    }
  });
  const intact = $derived(kind === "text" ? typeof artifact.output_text === "string" : bytes !== null);

  const imageUrl = $derived(
    kind === "image" && intact ? `data:${artifact.output_mime};base64,${artifact.output_base64}` : null,
  );

  // Audio and video play from an in-memory blob URL (CSP: media-src blob:).
  let mediaUrl = $state<string | null>(null);
  $effect(() => {
    if ((kind !== "audio" && kind !== "video") || !bytes) return;
    const url = URL.createObjectURL(new Blob([bytes.slice()], { type: artifact.output_mime }));
    mediaUrl = url;
    return () => {
      URL.revokeObjectURL(url);
      if (mediaUrl === url) mediaUrl = null;
    };
  });

  let videoEl = $state<HTMLVideoElement | null>(null);
  let hoverPlaying = false;
  function hoverPlay() {
    if (!videoEl || !videoEl.paused) return;
    hoverPlaying = true;
    void videoEl.play().catch(() => (hoverPlaying = false));
  }
  function hoverStop() {
    if (videoEl && hoverPlaying) videoEl.pause();
    hoverPlaying = false;
  }

  function detectDarkTheme(): boolean {
    if (typeof document === "undefined") return false;
    const explicit = document.documentElement.dataset.theme;
    if (explicit === "dark") return true;
    if (explicit === "light") return false;
    return window.matchMedia?.("(prefers-color-scheme: dark)").matches ?? false;
  }

  let showSource = $state(false);
  const svgDoc = $derived.by<string | null>(() => {
    if (kind !== "svg" || !intact || !artifact.output_base64) return null;
    try {
      return buildSvgArtifactDoc(artifact.output_base64, detectDarkTheme());
    } catch {
      return null;
    }
  });
  const svgSource = $derived.by<string>(() => {
    if (!showSource || !bytes) return "";
    try {
      return new TextDecoder("utf-8", { fatal: true }).decode(bytes);
    } catch {
      return "";
    }
  });

  function count(n: number, one: string, many = `${one}s`): string {
    return `${n.toLocaleString()} ${n === 1 ? one : many}`;
  }

  const glb = $derived(kind === "model" && bytes ? validateGlb(bytes) : null);
  const glbSummary = $derived(glb?.ok && glb.json ? summarizeGlb(glb.json) : null);
  let showPreview = $state(false);
  let geometry = $state<GlbPreviewGeometry | null>(null);
  let previewUnavailable = $state(false);
  function openPreview() {
    if (!glb) return;
    geometry = glbPreviewGeometry(glb);
    previewUnavailable = geometry === null;
    showPreview = geometry !== null;
  }

  const DEFAULT_YAW = 0.7;
  const DEFAULT_PITCH = -0.35;
  let yaw = $state(DEFAULT_YAW);
  let pitch = $state(DEFAULT_PITCH);
  let canvasEl = $state<HTMLCanvasElement | null>(null);
  let dragging: { x: number; y: number } | null = null;
  let frame = 0;

  function draw() {
    frame = 0;
    const canvas = canvasEl;
    const geo = geometry;
    const ctx = canvas?.getContext("2d");
    if (!canvas || !geo || !ctx) return;
    const width = canvas.clientWidth;
    const height = canvas.clientHeight;
    const dpr = window.devicePixelRatio || 1;
    canvas.width = Math.max(1, Math.round(width * dpr));
    canvas.height = Math.max(1, Math.round(height * dpr));
    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, width, height);
    const cy = Math.cos(yaw);
    const sy = Math.sin(yaw);
    const cp = Math.cos(pitch);
    const sp = Math.sin(pitch);
    const scale = (Math.min(width, height) * 0.44) / geo.radius;
    const [cx0, cy0, cz0] = geo.center;
    const p = geo.positions;
    const project = (index: number): [number, number] => {
      const x = p[index * 3]! - cx0;
      const y = p[index * 3 + 1]! - cy0;
      const z = p[index * 3 + 2]! - cz0;
      const x1 = x * cy + z * sy;
      const z1 = -x * sy + z * cy;
      const y2 = y * cp - z1 * sp;
      return [width / 2 + x1 * scale, height / 2 - y2 * scale];
    };
    ctx.strokeStyle = getComputedStyle(canvas).color;
    ctx.globalAlpha = 0.55;
    ctx.lineWidth = 0.6;
    ctx.beginPath();
    const edges = geo.edges;
    for (let i = 0; i < edges.length; i += 2) {
      const [ax, ay] = project(edges[i]!);
      const [bx, by] = project(edges[i + 1]!);
      ctx.moveTo(ax, ay);
      ctx.lineTo(bx, by);
    }
    ctx.stroke();
  }

  function scheduleDraw() {
    if (!frame) frame = requestAnimationFrame(draw);
  }

  $effect(() => {
    // Redraw whenever the view or the geometry changes.
    void yaw;
    void pitch;
    if (showPreview && canvasEl && geometry) scheduleDraw();
  });

  function onPointerDown(event: PointerEvent) {
    dragging = { x: event.clientX, y: event.clientY };
    canvasEl?.setPointerCapture(event.pointerId);
  }
  function onPointerMove(event: PointerEvent) {
    if (!dragging) return;
    yaw += (event.clientX - dragging.x) * 0.01;
    pitch = Math.max(-1.5, Math.min(1.5, pitch + (event.clientY - dragging.y) * 0.01));
    dragging = { x: event.clientX, y: event.clientY };
  }
  function onPointerUp(event: PointerEvent) {
    dragging = null;
    canvasEl?.releasePointerCapture(event.pointerId);
  }
  function onPreviewKey(event: KeyboardEvent) {
    const step = 0.15;
    if (event.key === "ArrowLeft") yaw -= step;
    else if (event.key === "ArrowRight") yaw += step;
    else if (event.key === "ArrowUp") pitch = Math.max(-1.5, pitch - step);
    else if (event.key === "ArrowDown") pitch = Math.min(1.5, pitch + step);
    else if (event.key === "Home") {
      yaw = DEFAULT_YAW;
      pitch = DEFAULT_PITCH;
    } else return;
    event.preventDefault();
  }
  const yawDegrees = $derived((((Math.round((yaw * 180) / Math.PI) % 360) + 360) % 360));

  onDestroy(() => {
    if (frame) cancelAnimationFrame(frame);
  });

  let saving = $state(false);
  async function save() {
    if (saving) return;
    saving = true;
    try {
      await onSave(artifact);
    } finally {
      saving = false;
    }
  }

  /** A fence longer than any backtick run inside, so text cannot escape it. */
  function fenced(text: string, lang: string): string {
    const longest = Math.max(2, ...Array.from(text.matchAll(/`+/g), (match) => match[0].length));
    const fence = "`".repeat(longest + 1);
    return `${fence}${lang}\n${text}\n${fence}`;
  }
  const textContent = $derived.by<string>(() => {
    const text = artifact.output_text ?? "";
    if (artifact.output_mime === "application/json") {
      try {
        return fenced(JSON.stringify(JSON.parse(text), null, 2), "json");
      } catch {
        return fenced(text, "");
      }
    }
    if (artifact.output_mime === "text/csv") return fenced(text, "csv");
    return text;
  });

  const routeText = $derived(capabilityRouteLabel(artifact.route));
  // Another device's self-chosen name is never shown, only its route.
  const providerText = $derived(displayProviderName(artifact));
  const verificationText = $derived(capabilityVerificationLabel(artifact.verification));
</script>

<figure class="cap-card" data-kind={kind ?? "unknown"} aria-label={`${title} from ${routeText}`}>
  <div class="cap-head">
    <span class="cap-icon" aria-hidden="true">
      {#if kind === "image" || kind === "svg"}
        <svg viewBox="0 0 20 20"><rect x="3" y="4" width="14" height="12" rx="2" /><circle cx="7.5" cy="8.5" r="1.5" /><path d="m4 15 4.5-4.5 3 3L14 11l3 3" /></svg>
      {:else if kind === "audio"}
        <svg viewBox="0 0 20 20"><path d="M3 9v2M6 6.5v7M9 4v12M12 7v6M15 5.5v9M18 8.5v3" /></svg>
      {:else if kind === "video"}
        <svg viewBox="0 0 20 20"><rect x="2.5" y="5" width="11" height="10" rx="2" /><path d="m13.5 9 4-2.5v7l-4-2.5" /></svg>
      {:else if kind === "model"}
        <svg viewBox="0 0 20 20"><path d="M10 2.5 16.5 6v8L10 17.5 3.5 14V6z" /><path d="M3.5 6 10 9.5 16.5 6M10 9.5v8" /></svg>
      {:else}
        <svg viewBox="0 0 20 20"><path d="M5 3.5h7l3 3v10H5z" /><path d="M12 3.5v3h3M7.5 10h5M7.5 13h5" /></svg>
      {/if}
    </span>
    <span class="cap-title">{title}</span>
    <span class="cap-meta">{artifact.output_mime} · {formatBytes(artifact.byte_len)}</span>
    <span class="cap-actions">
      {#if intact && kind === "text"}
        <button type="button" class="cap-btn" onclick={() => onCopy(artifact.output_text ?? "", title.toLowerCase())} title="Copy text">
          <svg viewBox="0 0 20 20" aria-hidden="true"><rect x="7" y="7" width="9.5" height="9.5" rx="2" /><path d="M13 7V5a1.5 1.5 0 0 0-1.5-1.5h-6A1.5 1.5 0 0 0 4 5v6a1.5 1.5 0 0 0 1.5 1.5H7" /></svg>
          Copy
        </button>
      {/if}
      {#if intact && kind === "image" && imageUrl && onExpandImage}
        <button type="button" class="cap-btn" onclick={() => onExpandImage?.(imageUrl!)} title="Expand image">
          <svg viewBox="0 0 20 20" aria-hidden="true"><path d="M12 3.5h4.5V8M8 16.5H3.5V12M16.5 3.5 11.5 8.5M3.5 16.5l5-5" /></svg>
          Expand
        </button>
      {/if}
      {#if intact && kind === "svg"}
        <button type="button" class="cap-btn" aria-pressed={showSource} onclick={() => (showSource = !showSource)} title="View SVG source">
          <svg viewBox="0 0 20 20" aria-hidden="true"><path d="M7 6 3 10l4 4M13 6l4 4-4 4" /></svg>
          {showSource ? "Preview" : "View Source"}
        </button>
      {/if}
      {#if intact && kind !== "text"}
        <button type="button" class="cap-btn" disabled={saving} onclick={save} title="Save to a file">
          <svg viewBox="0 0 20 20" aria-hidden="true"><path d="M10 3.5v9M6 8.5l4 4 4-4M4 16.5h12" /></svg>
          {saving ? "Saving…" : kind === "model" ? "Download .glb" : kind === "image" ? "Save" : "Download"}
        </button>
      {/if}
    </span>
  </div>

  <div class="cap-body">
    {#if !intact}
      <div class="cap-warning" role="alert">
        <svg viewBox="0 0 20 20" aria-hidden="true"><path d="M10 3 18 16.5H2z" /><path d="M10 8v4M10 14.2v.1" /></svg>
        This artifact failed its integrity check and was not displayed.
      </div>
    {:else if kind === "image" && imageUrl}
      {#if onExpandImage}
        <button type="button" class="cap-image-btn" onclick={() => onExpandImage?.(imageUrl!)} title="Expand image">
          <img src={imageUrl} alt={`${title} generated by ${providerText}`} />
        </button>
      {:else}
        <img class="cap-image" src={imageUrl} alt={`${title} generated by ${providerText}`} />
      {/if}
    {:else if kind === "audio"}
      {#if mediaUrl}
        <audio class="cap-audio" controls preload="metadata" src={mediaUrl}></audio>
      {/if}
    {:else if kind === "video"}
      {#if mediaUrl}
        <video
          class="cap-video"
          bind:this={videoEl}
          controls
          muted
          playsinline
          preload="metadata"
          src={mediaUrl}
          onpointerenter={hoverPlay}
          onpointerleave={hoverStop}
        ></video>
      {/if}
    {:else if kind === "svg" && svgDoc}
      {#if showSource}
        <pre class="cap-source">{svgSource}</pre>
      {:else}
        <iframe class="cap-svg-frame" title={`${title} (sandboxed)`} srcdoc={svgDoc} {...SVG_FRAME_ATTRIBUTES}></iframe>
      {/if}
    {:else if kind === "model" && glb}
      {#if !glb.ok}
        <div class="cap-warning" role="alert">Not a valid glTF 2.0 binary: {glb.error}</div>
      {:else if glbSummary}
        {#if showPreview}
          <canvas
            class="cap-model-canvas"
            bind:this={canvasEl}
            role="slider"
            tabindex="0"
            aria-label="Rotate 3D model preview. Drag or use arrow keys; Home resets."
            aria-valuemin={0}
            aria-valuemax={359}
            aria-valuenow={yawDegrees}
            aria-valuetext={`Rotated ${yawDegrees} degrees`}
            onpointerdown={onPointerDown}
            onpointermove={onPointerMove}
            onpointerup={onPointerUp}
            onpointercancel={onPointerUp}
            onkeydown={onPreviewKey}
          ></canvas>
        {/if}
        <dl class="cap-model-facts">
          <div><dt>Meshes</dt><dd>{glbSummary.meshes}{glbSummary.primitives !== glbSummary.meshes ? ` (${count(glbSummary.primitives, "part")})` : ""}</dd></div>
          <div><dt>Geometry</dt><dd>{count(glbSummary.vertices, "vertex", "vertices")} · {count(glbSummary.triangles, "triangle")}</dd></div>
          <div><dt>Materials</dt><dd>{glbSummary.materials}{glbSummary.textures > 0 ? ` · ${count(glbSummary.textures, "texture")}` : ""}</dd></div>
          {#if glbSummary.size}
            <div><dt>Size</dt><dd>{formatModelSize(glbSummary.size)}</dd></div>
          {/if}
          {#if glbSummary.animations > 0}
            <div><dt>Animations</dt><dd>{glbSummary.animations}</dd></div>
          {/if}
          {#if glbSummary.generator}
            <div><dt>Generator</dt><dd>{glbSummary.generator}</dd></div>
          {/if}
        </dl>
        {#if glbSummary.externalUris > 0}
          <div class="cap-note">
            References {glbSummary.externalUris} external {glbSummary.externalUris === 1 ? "resource" : "resources"}. LUCID never fetches them.
          </div>
        {/if}
        <div class="cap-model-row">
          {#if !showPreview}
            <button type="button" class="cap-btn" onclick={openPreview} disabled={previewUnavailable}>
              <svg viewBox="0 0 20 20" aria-hidden="true"><path d="M10 2.5 16.5 6v8L10 17.5 3.5 14V6z" /><path d="M3.5 6 10 9.5 16.5 6M10 9.5v8" /></svg>
              {previewUnavailable ? "Preview unavailable for this file" : "Show wireframe preview"}
            </button>
          {:else}
            <span class="cap-hint">Wireframe preview · drawn on this device, no network</span>
            <button type="button" class="cap-btn" onclick={() => { yaw = DEFAULT_YAW; pitch = DEFAULT_PITCH; }}>Reset view</button>
          {/if}
        </div>
      {/if}
    {:else if kind === "text"}
      <div class="cap-text">
        <RichMessage content={textContent} {onCopy} />
      </div>
    {/if}
  </div>

  <figcaption class="cap-prov" class:public={artifact.route === "public-pool"} class:verified={artifact.verification !== "local"}>
    <span class="cap-prov-dot" aria-hidden="true"></span>
    <span class="cap-prov-key">Route</span>
    <span>{routeText}</span>
    <span class="cap-prov-key">Verification</span>
    <span>{verificationText}</span>
    <span class="cap-prov-sep" aria-hidden="true">·</span>
    <span class="cap-prov-provider">{providerText}</span>
    <span class="cap-prov-sep" aria-hidden="true">·</span>
    <span>{formatLatency(artifact.latency_ms)}</span>
    {#if artifactRef}
      <span class="cap-prov-sep" aria-hidden="true">·</span>
      <span class="cap-prov-ref" title={`SHA-256 ${artifact.artifact_sha256}`}>{artifactRef}</span>
    {/if}
  </figcaption>
</figure>

<style>
  .cap-card {
    margin: 8px 0;
    max-width: 560px;
    border: 1px solid var(--border);
    border-radius: 12px;
    background: var(--bg-elevated);
    overflow: hidden;
    display: flex;
    flex-direction: column;
  }

  .cap-head {
    display: flex;
    align-items: center;
    gap: 7px;
    padding: 8px 10px;
    border-bottom: 1px solid var(--border);
    min-width: 0;
  }

  .cap-icon {
    display: inline-flex;
    color: var(--text-secondary);
  }

  .cap-icon svg,
  .cap-btn svg,
  .cap-warning svg {
    width: 15px;
    height: 15px;
    fill: none;
    stroke: currentColor;
    stroke-width: 1.5;
    stroke-linecap: round;
    stroke-linejoin: round;
    flex-shrink: 0;
  }

  .cap-title {
    font-size: 12.5px;
    font-weight: 600;
    color: var(--text);
    white-space: nowrap;
  }

  .cap-meta {
    font-size: 11px;
    color: var(--text-secondary);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
    min-width: 0;
  }

  .cap-actions {
    margin-left: auto;
    display: inline-flex;
    gap: 4px;
    flex-shrink: 0;
  }

  .cap-btn {
    height: 24px;
    padding: 0 8px;
    border: 1px solid transparent;
    border-radius: 6px;
    background: transparent;
    color: var(--text-secondary);
    font-size: 11.5px;
    display: inline-flex;
    align-items: center;
    gap: 4px;
  }

  .cap-btn:hover:not(:disabled),
  .cap-btn[aria-pressed="true"] {
    background: var(--bg-subtle);
    color: var(--text);
  }

  .cap-btn:disabled {
    opacity: 0.55;
  }

  .cap-body {
    padding: 10px;
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .cap-image-btn {
    padding: 0;
    border: none;
    background: none;
    cursor: zoom-in;
    display: block;
  }

  .cap-image-btn img,
  .cap-image {
    width: 100%;
    max-height: 520px;
    object-fit: contain;
    border-radius: 9px;
    display: block;
  }

  .cap-audio {
    width: 100%;
  }

  .cap-video {
    width: 100%;
    max-height: 420px;
    border-radius: 9px;
    background: #000;
  }

  .cap-svg-frame {
    width: 100%;
    height: 340px;
    border: none;
    border-radius: 9px;
    background: var(--bg);
  }

  .cap-source {
    margin: 0;
    max-height: 340px;
    overflow: auto;
    padding: 10px;
    border-radius: 9px;
    background: var(--bg-subtle);
    font-size: 11.5px;
    white-space: pre-wrap;
    word-break: break-all;
  }

  .cap-model-canvas {
    width: 100%;
    height: 300px;
    border-radius: 9px;
    background: var(--bg);
    color: var(--text);
    cursor: grab;
    touch-action: none;
    display: block;
  }

  .cap-model-canvas:active {
    cursor: grabbing;
  }

  .cap-model-canvas:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  .cap-model-facts {
    margin: 0;
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(200px, 1fr));
    gap: 4px 14px;
    font-size: 12px;
  }

  .cap-model-facts div {
    display: flex;
    gap: 6px;
    min-width: 0;
  }

  .cap-model-facts dt {
    color: var(--text-secondary);
    min-width: 72px;
  }

  .cap-model-facts dd {
    margin: 0;
    color: var(--text);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .cap-model-row {
    display: flex;
    align-items: center;
    gap: 8px;
    flex-wrap: wrap;
  }

  .cap-hint,
  .cap-note {
    font-size: 11.5px;
    color: var(--text-secondary);
  }

  .cap-warning {
    display: flex;
    align-items: center;
    gap: 7px;
    font-size: 12px;
    color: var(--amber);
  }

  .cap-text {
    font-size: 13.5px;
    max-height: 420px;
    overflow: auto;
  }

  .cap-prov {
    display: flex;
    align-items: center;
    flex-wrap: wrap;
    gap: 5px;
    padding: 7px 10px;
    border-top: 1px solid var(--border);
    font-size: 11px;
    color: var(--text-secondary);
  }

  .cap-prov-dot {
    width: 6px;
    height: 6px;
    border-radius: 999px;
    background: var(--text-secondary);
  }

  .cap-prov.verified .cap-prov-dot {
    background: var(--green);
  }

  .cap-prov.public .cap-prov-dot {
    background: var(--amber);
  }

  .cap-prov.public {
    color: var(--amber);
  }

  .cap-prov-key {
    margin-left: 4px;
    font-size: 10px;
    font-weight: 600;
    letter-spacing: 0.02em;
    text-transform: uppercase;
    opacity: 0.7;
  }

  .cap-prov-sep {
    opacity: 0.6;
  }

  .cap-prov-provider {
    color: var(--text);
    font-weight: 520;
  }

  .cap-prov.public .cap-prov-provider {
    color: inherit;
  }

  .cap-prov-ref {
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
  }
</style>
