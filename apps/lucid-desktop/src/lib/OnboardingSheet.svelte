<script lang="ts">
  import lucidLogo from "../../src-tauri/icons/128x128@2x.png";
  import type { DaemonStatus, HardwareCapability } from "./api";

  interface Props {
    hardware: HardwareCapability;
    status: DaemonStatus;
    busy: boolean;
    error?: string | null;
    adjustMode?: boolean;
    embedded?: boolean;
    canInstallImageRuntime?: boolean;
    storageDir?: string | null;
    storageIsCustom?: boolean;
    storageBusy?: boolean;
    onChooseStorageDir?: () => Promise<void> | void;
    onResetStorageDir?: () => Promise<void> | void;
    onAutoSave?: (args: {
      memory_budget_bytes: number | null;
      disk_budget_bytes: number;
    }) => Promise<void> | void;
    onComplete: (args: {
      sharing_enabled: boolean;
      memory_budget_bytes: number | null;
      disk_budget_bytes: number | null;
      device_name: string | null;
      open_pairing?: boolean;
      install_image_runtime?: boolean;
      public_consume_enabled?: boolean;
    }) => Promise<void> | void;
    onCancel?: () => void;
  }

  const GIB = 1024 ** 3;
  const TIB = 1024 ** 4;

  let {
    hardware,
    status,
    busy,
    error = null,
    adjustMode = false,
    embedded = false,
    canInstallImageRuntime = false,
    storageDir = null,
    storageIsCustom = false,
    storageBusy = false,
    onChooseStorageDir,
    onResetStorageDir,
    onAutoSave,
    onComplete,
    onCancel,
  }: Props = $props();

  const torActive = $derived(Boolean(status.tor_socks5_active));
  const canContribute = $derived(
    !torActive && (hardware.can_contribute ?? hardware.gpu_backend !== "cpu")
  );
  const isDiscreteGpu = $derived(
    hardware.gpu_backend !== "metal" &&
      hardware.gpu_backend !== "cpu" &&
      (hardware.gpu_vram_bytes ?? 0) > 0
  );
  // Intel Macs are consumer-first: they use models on the Trusted Circle or
  // the Public Pool and never host local model weights.
  const isIntelMac = $derived(hardware.os === "macos" && hardware.arch === "x86_64");

  const totalPoolBytes = $derived(
    isDiscreteGpu ? (hardware.gpu_vram_bytes ?? hardware.total_memory_bytes) : hardware.total_memory_bytes
  );
  const totalPoolGb = $derived(Math.max(1, Math.round(totalPoolBytes / GIB)));
  const recommendedMaxMemGb = $derived(
    Math.min(
      totalPoolGb,
      Math.max(
        1,
        Math.floor(
          (hardware.max_memory_budget_bytes ?? Math.floor(totalPoolBytes * 0.75)) / GIB
        )
      )
    )
  );
  const recommendedMemGb = $derived(
    Math.min(
      recommendedMaxMemGb,
      Math.max(
        1,
        Math.round(
          (hardware.recommended_memory_budget_bytes ?? Math.floor(totalPoolBytes * 0.5)) / GIB
        )
      )
    )
  );

  const freeDiskBytes = $derived(hardware.free_disk_bytes ?? 0);
  const totalFreeDiskGb = $derived(Math.max(0, Math.floor(freeDiskBytes / GIB)));
  const recommendedMaxDiskGb = $derived(
    Math.min(
      totalFreeDiskGb,
      Math.max(
        0,
        Math.floor((hardware.max_disk_budget_bytes ?? Math.max(0, freeDiskBytes - 20 * GIB)) / GIB)
      )
    )
  );
  const recommendedDiskGb = $derived(
    Math.min(
      recommendedMaxDiskGb,
      Math.round((hardware.recommended_disk_budget_bytes ?? Math.min(recommendedMaxDiskGb * GIB, 100 * GIB)) / GIB)
    )
  );

  const initialMemGb = () => {
    if (!status.providing_enabled && adjustMode && (status.cluster_helper_budget_bytes ?? 0) === 0) {
      return 0;
    }
    if (status.cluster_helper_budget_bytes && status.cluster_helper_budget_bytes > 0) {
      return Math.min(totalPoolGb, Math.max(0, Math.round(status.cluster_helper_budget_bytes / GIB)));
    }
    return recommendedMemGb;
  };
  const initialDiskGb = () => {
    if (status.disk_budget_bytes !== undefined && status.disk_budget_bytes !== null) {
      return Math.min(totalFreeDiskGb, Math.max(0, Math.round(status.disk_budget_bytes / GIB)));
    }
    return recommendedDiskGb;
  };

  let memoryGb = $state(0);
  let diskGb = $state(0);
  let deviceNameDraft = $state("");
  let onboardingStep = $state<"choose" | "limits" | "images">("choose");
  let initialized = $state(false);
  let lastStorageDir = $state<string | null>(null);
  let autoSaveState = $state<"idle" | "saving" | "saved" | "error">("idle");
  let autoSaveError = $state<string | null>(null);
  let autoSaveSeq = 0;

  async function commitEmbeddedBudgets() {
    if (!embedded || !onAutoSave) return;
    const seq = ++autoSaveSeq;
    autoSaveState = "saving";
    autoSaveError = null;
    try {
      await onAutoSave({
        memory_budget_bytes: memoryGb > 0 ? memoryGb * GIB : null,
        disk_budget_bytes: diskGb * GIB,
      });
      if (seq === autoSaveSeq) {
        autoSaveState = "saved";
      }
    } catch (err) {
      if (seq === autoSaveSeq) {
        autoSaveState = "error";
        autoSaveError = err instanceof Error ? err.message : String(err);
      }
    }
  }

  $effect(() => {
    if (!initialized) {
      memoryGb = initialMemGb();
      diskGb = initialDiskGb();
      deviceNameDraft = (status.device_name ?? hardware.device_name ?? "This Device").trim();
      lastStorageDir = storageDir ?? null;
      initialized = true;
    }
  });

  // When the user switches model storage to another drive, clamp/re-sync disk slider range.
  $effect(() => {
    const currentDir = storageDir ?? null;
    if (initialized && currentDir !== lastStorageDir) {
      lastStorageDir = currentDir;
      diskGb = Math.min(totalFreeDiskGb, diskGb > 0 ? diskGb : recommendedDiskGb);
    }
  });

  function formatStorageLabel(bytes: number): string {
    if (bytes >= TIB) return `${(bytes / TIB).toFixed(1)} TB`;
    if (bytes >= GIB) return `${Math.round(bytes / GIB)} GB`;
    return "0 GB";
  }

  function formatGb(gb: number): string {
    if (gb >= 1024) return `${(gb / 1024).toFixed(1)} TB`;
    return `${gb} GB`;
  }

  const osFriendly = $derived(
    hardware.os === "macos" ? "macOS" : hardware.os === "windows" ? "Windows" : "your OS"
  );

  const hardwarePill = $derived.by(() => {
    const chip =
      hardware.gpu_name ??
      (hardware.gpu_backend === "metal"
        ? "Apple Silicon"
        : isIntelMac
          ? "Intel Mac"
          : `${hardware.cpu_cores}-core CPU`);
    const memPart = isDiscreteGpu
      ? `${totalPoolGb} GB VRAM`
      : `${Math.round(hardware.total_memory_bytes / GIB)} GB Memory`;
    const diskPart = freeDiskBytes > 0 ? ` · ${formatStorageLabel(freeDiskBytes)} Free` : "";
    return `${chip} · ${memPart}${diskPart}`;
  });

  const memPercent = $derived(totalPoolGb > 0 ? Math.min(100, (memoryGb / totalPoolGb) * 100) : 0);
  const memRecMaxFrac = $derived(totalPoolGb > 0 ? Math.min(1, recommendedMaxMemGb / totalPoolGb) : 1);
  const memRecMaxPct = $derived(memRecMaxFrac * 100);
  const isOverRecommendedMem = $derived(memoryGb > recommendedMaxMemGb);

  const diskSliderMax = $derived(Math.max(1, totalFreeDiskGb));
  const diskStep = $derived(totalFreeDiskGb >= 500 ? 10 : totalFreeDiskGb >= 100 ? 5 : 1);
  const diskPercent = $derived(totalFreeDiskGb > 0 ? Math.min(100, (diskGb / totalFreeDiskGb) * 100) : 0);
  const diskRecMaxFrac = $derived(totalFreeDiskGb > 0 ? Math.min(1, recommendedMaxDiskGb / totalFreeDiskGb) : 1);
  const diskRecMaxPct = $derived(diskRecMaxFrac * 100);
  const isOverRecommendedDisk = $derived(totalFreeDiskGb > 0 && diskGb > recommendedMaxDiskGb);
  const leavesDiskGb = $derived(Math.max(0, totalFreeDiskGb - diskGb));

  const leavesGb = $derived(Math.max(0, totalPoolGb - memoryGb));
  const isRecommendedMem = $derived(memoryGb === recommendedMemGb);
  const deviceLabel = $derived(
    deviceNameDraft.trim() || status.device_name || hardware.device_name || "This Device"
  );

  function sliderTrackStyle(pct: number, recPct: number, over: boolean): string {
    if (over) {
      return `background: linear-gradient(to right, var(--accent) 0%, var(--accent) ${recPct}%, var(--amber) ${recPct}%, var(--amber) ${pct}%, rgba(217, 119, 6, 0.16) ${pct}%, rgba(217, 119, 6, 0.16) 100%)`;
    }
    return `background: linear-gradient(to right, var(--accent) 0%, var(--accent) ${pct}%, var(--onboard-track-bg) ${pct}%, var(--onboard-track-bg) ${recPct}%, rgba(217, 119, 6, 0.14) ${recPct}%, rgba(217, 119, 6, 0.14) 100%)`;
  }

  const shouldOfferImageRuntime = $derived(
    !embedded && !adjustMode && !torActive && canContribute && canInstallImageRuntime
  );
  const showChooseStep = $derived(
    !embedded && !adjustMode && !torActive && onboardingStep === "choose"
  );

  async function finishShare(installImageRuntime: boolean) {
    if (busy || storageBusy) return;
    const sharing = memoryGb > 0;
    await onComplete({
      sharing_enabled: sharing,
      memory_budget_bytes: sharing ? memoryGb * GIB : null,
      disk_budget_bytes: diskGb * GIB,
      device_name: embedded || torActive ? null : deviceLabel,
      install_image_runtime: sharing && installImageRuntime,
    });
  }

  async function submitRecommendedPrivate() {
    if (busy || storageBusy) return;
    const mem = canContribute ? recommendedMemGb : 0;
    const disk = canContribute ? recommendedDiskGb : 0;
    const sharing = mem > 0;
    await onComplete({
      sharing_enabled: sharing,
      memory_budget_bytes: sharing ? mem * GIB : null,
      disk_budget_bytes: disk * GIB,
      device_name: embedded || torActive ? null : deviceLabel,
      install_image_runtime: false,
    });
  }

  async function submitPublicPool() {
    if (busy || storageBusy) return;
    await onComplete({
      sharing_enabled: false,
      memory_budget_bytes: null,
      disk_budget_bytes: 0,
      device_name: embedded || torActive ? null : deviceLabel,
      public_consume_enabled: true,
    });
  }

  async function submitShare() {
    if (busy || storageBusy) return;
    if (shouldOfferImageRuntime && memoryGb > 0 && onboardingStep === "limits") {
      onboardingStep = "images";
      return;
    }
    await finishShare(false);
  }

  async function submitClientOnly(openPairing: boolean) {
    if (busy || storageBusy) return;
    await onComplete({
      sharing_enabled: false,
      memory_budget_bytes: null,
      disk_budget_bytes: 0,
      device_name: embedded || torActive ? null : deviceLabel,
      open_pairing: openPairing,
    });
  }
</script>

<div class:onboard-backdrop={!embedded} class:onboard-embedded={embedded}>
  <div class:onboard-sheet={!embedded} class:onboard-embedded-inner={embedded}>
    {#if !embedded}
      <div class="emblem" aria-hidden="true">
        <img class="emblem-logo" src={lucidLogo} alt="" width="44" height="44" />
      </div>
    {/if}

    {#if !embedded && error}
      <div class="onboard-error" role="alert">{error}</div>
    {/if}

    {#if showChooseStep}
      <div class="eyebrow">LUCID</div>
      <h1>Welcome to LUCID.</h1>
      <p class="client-sub">
        {#if isIntelMac}
          Your Intel Mac connects instantly, with no models to download: text chat and $agent specialists on the Public Pool, plus MCP tools and the Capability Mesh through your Trusted Circle.
        {:else}
          Private AI on your own hardware, or instant chat on the community pool — you stay in control.
        {/if}
      </p>
      <div class="hw-pill">{hardwarePill}</div>

      <div class="choice-stack" role="group" aria-label="Choose how to start with LUCID">
        <button
          type="button"
          class="choice-card choice-featured"
          onclick={() => void submitPublicPool()}
          disabled={busy || storageBusy}
        >
          <div class="choice-top">
            <span class="choice-title">Start Chatting Now</span>
            <span class="choice-badge public">Public Pool · Instant</span>
          </div>
          <p class="choice-desc">
            {#if isIntelMac}
              Text chat and $agent specialists right away on volunteer GPUs with an isolated ephemeral identity. Zero download — add your Trusted Circle anytime for MCP tools and the Capability Mesh.
            {:else}
              Chat right away on volunteer GPUs with an isolated ephemeral identity. Zero download, text-only — switch to private local AI anytime.
            {/if}
          </p>
        </button>

        {#if canContribute}
          <div class="choice-card choice-local">
            <button
              type="button"
              class="choice-card-hit"
              onclick={() => void submitRecommendedPrivate()}
              disabled={busy || storageBusy}
            >
              <div class="choice-top">
                <span class="choice-title">Run Privately on This Device</span>
                <span class="choice-badge private">Private · Local</span>
              </div>
              <p class="choice-desc">
                Keep every prompt on your own hardware using safe defaults ({formatGb(recommendedMemGb)} memory · {formatGb(recommendedDiskGb)} disk). Auto-pauses on battery.
              </p>
            </button>
            <div class="choice-subaction">
              <button
                type="button"
                class="choice-link"
                onclick={() => (onboardingStep = "limits")}
                disabled={busy || storageBusy}
              >
                Customize memory, disk &amp; device name…
              </button>
            </div>
          </div>
        {/if}

        <button
          type="button"
          class="choice-card"
          onclick={() => void submitClientOnly(true)}
          disabled={busy || storageBusy}
        >
          <div class="choice-top">
            <span class="choice-title">Join a Trusted Circle</span>
            <span class="choice-badge">Your Devices</span>
          </div>
          <p class="choice-desc">
            {#if isIntelMac}
              Use the models on your other Macs and PCs from here, with MCP tools and the Capability Mesh. Have a <span class="mono">lucid://join/…</span> invite? Connect directly with end-to-end encryption.
            {:else}
              Have a <span class="mono">lucid://join/…</span> invite from another Mac, PC, or friend? Connect directly with end-to-end encryption.
            {/if}
          </p>
        </button>
      </div>

      <div class="choose-footer">
        <span class="choose-footnote">
          {busy ? "Setting up LUCID…" : "Private by default. Nothing leaves your device unless you pick a network route."}
        </span>
      </div>
    {:else if canContribute && onboardingStep === "images" && !embedded && !adjustMode}
      <div class="eyebrow">STEP 2 OF 2 · OPTIONAL</div>
      <h1>Enable local image generation?</h1>
      <p class="client-sub">
        Download and verify the pinned <span class="mono">stable-diffusion.cpp</span> runtime so you can create images privately on this device.
      </p>

      <section class="client-card">
        <div class="client-top">
          <div class="client-hw">Local Image Runtime</div>
          <span class="client-badge">SHA-256 Verified</span>
        </div>
        <p class="client-explain">
          Runs locally on your GPU through LUCID’s shared workload scheduler. You can also install or verify it anytime in Settings → Images.
        </p>
        <ul class="client-checks">
          <li>Private local generation — never leaves your device</li>
          <li>Stays inactive until you download an image model in Models → Images</li>
          <li>Does not share image GPU capacity unless you opt in later</li>
        </ul>
      </section>

      <div class="sheet-footer">
        <div class="step-left-actions">
          <button
            type="button"
            class="ghost-btn"
            onclick={() => (onboardingStep = "limits")}
            disabled={busy}
          >
            Back
          </button>
          <button
            type="button"
            class="ghost-btn"
            onclick={() => void finishShare(false)}
            disabled={busy}
          >
            Skip
          </button>
        </div>
        <button
          type="button"
          class="apple-primary"
          onclick={() => void finishShare(true)}
          disabled={busy}
        >
          {busy ? "Setting up…" : "Install & Finish"}
        </button>
      </div>
    {:else if canContribute}
      {#if !embedded}
        <div class="eyebrow">LUCID</div>
        <h1>{adjustMode ? "Adjust your comfort level." : "Share what feels comfortable."}</h1>
      {/if}
      <div class="hw-pill" class:embedded-pill={embedded}>{hardwarePill}</div>

      {#if !embedded}
        <section class="slider-card name-card">
          <div class="name-row">
            <div class="name-label-col">
              <label class="card-title" for="onboard-device-name">Device Name</label>
              <div class="card-question">
                Shown to devices in your Trusted Circle (defaults to this system’s name).
              </div>
            </div>
            <input
              id="onboard-device-name"
              type="text"
              class="name-input"
              maxlength="64"
              placeholder={hardware.device_name ?? "This Device"}
              bind:value={deviceNameDraft}
              disabled={busy || storageBusy}
            />
          </div>
        </section>
      {/if}

      <section class="slider-card">
        <div class="card-top">
          <div>
            <div class="card-title">{isDiscreteGpu ? "Graphics Memory" : "Memory"}</div>
            <div class="card-question">
              How much of your {totalPoolGb} GB {isDiscreteGpu ? "graphics memory" : "memory"} can LUCID use?
            </div>
          </div>
          <div class="value-col">
            <span class="value-big" class:amber={isOverRecommendedMem}>{formatGb(memoryGb)}</span>
            {#if isOverRecommendedMem}
              <span class="rec-tag warn">Dedicated</span>
            {:else if isRecommendedMem}
              <span class="rec-tag">Recommended</span>
            {/if}
          </div>
        </div>

        <div class="slider-wrap">
          <div class="slider-track-box">
            <input
              type="range"
              min="0"
              max={totalPoolGb}
              step="1"
              bind:value={memoryGb}
              onchange={() => void commitEmbeddedBudgets()}
              disabled={busy || storageBusy}
              style={sliderTrackStyle(memPercent, memRecMaxPct, isOverRecommendedMem)}
              aria-label="Memory budget in gigabytes"
            />
            {#if recommendedMaxMemGb < totalPoolGb}
              <span
                class="rec-max-marker"
                style={`--rec-frac: ${memRecMaxFrac}`}
                title={`Recommended ceiling: ${formatGb(recommendedMaxMemGb)}`}
                aria-hidden="true"
              ></span>
            {/if}
          </div>
          <div class="ticks">
            <span>0 GB</span>
            <span class="tick-rec" class:active={memoryGb === recommendedMaxMemGb}>
              Rec. max {formatGb(recommendedMaxMemGb)}
            </span>
            <span>{formatGb(totalPoolGb)} total</span>
          </div>
        </div>

        <p class="card-note" class:warn-note={isOverRecommendedMem}>
          {#if memoryGb === 0}
            Sharing is off — this device will run in Chat &amp; Client Mode only.
          {:else if isOverRecommendedMem}
            Dedicated mode — above the recommended {formatGb(recommendedMaxMemGb)} ceiling ({formatGb(leavesGb)} left for {osFriendly}). Ideal for a dedicated AI machine; other apps may slow down.
          {:else if isDiscreteGpu}
            Reserves {leavesGb} GB VRAM for your display and apps. Auto-pauses on battery.
          {:else}
            Leaves {leavesGb} GB free for {osFriendly} and your apps. Auto-pauses on battery.
          {/if}
        </p>
      </section>

      <section class="slider-card">
        <div class="card-top">
          <div>
            <div class="card-title">Disk</div>
            <div class="card-question">
              {#if freeDiskBytes > 0}
                How much of your remaining {formatStorageLabel(freeDiskBytes)} disk can LUCID use?
              {:else}
                How much local disk space can LUCID use for models?
              {/if}
            </div>
          </div>
          <div class="value-col">
            <span class="value-big" class:amber={isOverRecommendedDisk}>{formatGb(diskGb)}</span>
            {#if isOverRecommendedDisk}
              <span class="rec-tag warn">Over recommended</span>
            {/if}
          </div>
        </div>

        <div class="slider-wrap">
          <div class="slider-track-box">
            <input
              type="range"
              min="0"
              max={diskSliderMax}
              step={diskStep}
              bind:value={diskGb}
              onchange={() => void commitEmbeddedBudgets()}
              disabled={busy || storageBusy || totalFreeDiskGb === 0}
              style={sliderTrackStyle(diskPercent, diskRecMaxPct, isOverRecommendedDisk)}
              aria-label="Disk budget in gigabytes"
            />
            {#if totalFreeDiskGb > 0 && recommendedMaxDiskGb < totalFreeDiskGb}
              <span
                class="rec-max-marker"
                style={`--rec-frac: ${diskRecMaxFrac}`}
                title={`Recommended ceiling: ${formatGb(recommendedMaxDiskGb)}`}
                aria-hidden="true"
              ></span>
            {/if}
          </div>
          <div class="ticks">
            <span>0 GB</span>
            {#if recommendedMaxDiskGb > 0 && recommendedMaxDiskGb < totalFreeDiskGb}
              <span class="tick-rec" class:active={diskGb === recommendedMaxDiskGb}>
                Rec. max {formatGb(recommendedMaxDiskGb)}
              </span>
            {/if}
            <span>{formatGb(totalFreeDiskGb)} free</span>
          </div>
        </div>

        <p class="card-note" class:warn-note={isOverRecommendedDisk}>
          {#if diskGb === 0}
            Helper-only storage — LUCID won’t save model files on this disk.
          {:else if isOverRecommendedDisk}
            Above the recommended {formatGb(recommendedMaxDiskGb)} ceiling — leaves {formatGb(leavesDiskGb)} free on this volume.
          {:else}
            Used only for local AI models. Clear or change anytime.
          {/if}
        </p>

        {#if onChooseStorageDir && !torActive}
          <div class="storage-divider"></div>
          <div class="storage-row">
            <div class="storage-info">
              <div class="storage-label">
                Model Storage Disk
                {#if storageIsCustom}
                  <span class="rec-tag">Custom</span>
                {/if}
              </div>
              <div class="storage-path mono" title={storageDir ?? "Default LUCID folder"}>
                {storageDir ?? "Default LUCID folder"}
              </div>
            </div>
            <div class="storage-actions">
              <button
                type="button"
                class="storage-btn"
                disabled={busy || storageBusy}
                onclick={() => void onChooseStorageDir?.()}
              >
                {storageBusy ? "Restarting…" : "Change Disk…"}
              </button>
              {#if storageIsCustom && onResetStorageDir}
                <button
                  type="button"
                  class="storage-btn ghost"
                  disabled={busy || storageBusy}
                  onclick={() => void onResetStorageDir?.()}
                >
                  Reset
                </button>
              {/if}
            </div>
          </div>
          <p class="card-note">
            Changing storage location restarts the local engine. Previously downloaded models stay on their original disk.
          </p>
        {/if}
      </section>

      <div class="sheet-footer" class:embedded-footer={embedded}>
        {#if embedded && onAutoSave}
          <span class="embedded-hint" role={autoSaveState === "error" ? "alert" : "status"}>
            {#if autoSaveState === "saving"}
              Saving changes…
            {:else if autoSaveState === "error"}
              Could not save: {autoSaveError ?? "unknown error"}
            {:else if autoSaveState === "saved"}
              Saved · Changes apply immediately across your Trusted Circle.
            {:else}
              Changes save automatically and apply immediately across your Trusted Circle.
            {/if}
          </span>
        {:else}
          {#if embedded}
            <span class="embedded-hint">Changes apply immediately across your Trusted Circle.</span>
          {:else if adjustMode && onCancel}
            <button class="ghost-btn" onclick={onCancel} disabled={busy || storageBusy}>Cancel</button>
          {:else}
            <div class="step-left-actions">
              <button
                type="button"
                class="ghost-btn"
                onclick={() => (onboardingStep = "choose")}
                disabled={busy || storageBusy}
              >
                Back
              </button>
              <button class="ghost-btn" onclick={() => submitClientOnly(false)} disabled={busy || storageBusy}>
                Just use Chat (don’t share)
              </button>
            </div>
          {/if}
          <button class="apple-primary" onclick={submitShare} disabled={busy || storageBusy}>
            {busy ? "Saving…" : adjustMode || embedded ? "Save Changes" : "Continue"}
          </button>
        {/if}
      </div>
    {:else if torActive}
      <div class="eyebrow">LUCID · TOR SOCKS5</div>
      <h1>Private Join-Only Mode.</h1>
      <p class="client-sub">
        All peer connections route strictly through Tor ({status.tor_socks5_proxy ?? "127.0.0.1:9050"}).
      </p>

      <section class="client-card tor-card">
        <div class="client-top">
          <div class="client-hw">{hardwarePill}</div>
          <span class="client-badge tor-badge">Tor SOCKS5 · Protected</span>
        </div>
        <p class="client-explain">
          Direct TCP/QUIC sockets, mDNS, clearnet DNS bootstrap, local model hosting, and automatic update checks are disabled to protect your anonymity.
        </p>
        <ul class="client-checks">
          <li>Fail-closed Tor SOCKS5 + native v3 .onion transport</li>
          <li>Zero clearnet DNS leaks or local network probing</li>
          <li>RAM-only local chat session with zero local disk hosting</li>
        </ul>
      </section>

      <div class="sheet-footer">
        {#if adjustMode && onCancel}
          <button class="ghost-btn" onclick={onCancel} disabled={busy}>Close</button>
        {:else}
          <button class="ghost-btn" onclick={() => submitClientOnly(false)} disabled={busy}>
            Skip for Now
          </button>
        {/if}
        <button class="apple-primary" onclick={() => submitClientOnly(true)} disabled={busy}>
          {busy ? "Starting…" : "Connect Over Tor"}
        </button>
      </div>
    {:else}
      <h1>Ready to use LUCID.</h1>
      <p class="client-sub">
        {#if isIntelMac}
          This Intel Mac connects to your Trusted Circle or the Public Pool instead of hosting models locally.
        {:else}
          This {hardware.os === "macos" ? "Mac" : "computer"} will connect to your other devices instead of hosting models locally.
        {/if}
      </p>

      <section class="client-card">
        <div class="client-top">
          <div class="client-hw">{hardwarePill}</div>
          <span class="client-badge">Client Mode</span>
        </div>
        {#if !embedded}
          <div class="name-row client-name-row">
            <label class="card-title" for="onboard-client-device-name">Device Name</label>
            <input
              id="onboard-client-device-name"
              type="text"
              class="name-input"
              maxlength="64"
              placeholder={hardware.device_name ?? "This Device"}
              bind:value={deviceNameDraft}
              disabled={busy}
            />
          </div>
        {/if}
        {#if isIntelMac}
          <p class="client-explain">
            LUCID on an Intel Mac is built for connecting, not hosting: models run on your Trusted Circle or the Public Pool, so this Mac stays fast and quiet.
          </p>
          <ul class="client-checks">
            <li>Text chat and $agent specialists on the Public Pool or your Trusted Circle</li>
            <li>MCP tools and the Capability Mesh through your Trusted Circle</li>
            <li>No model downloads and zero GPU load</li>
          </ul>
        {:else}
          <p class="client-explain">
            {hardware.contribute_reason ??
              "This computer doesn't have enough graphics memory to host AI models smoothly — so LUCID won't slow it down by asking it to share."}
          </p>
          <ul class="client-checks">
            <li>Instant access to models on your other devices</li>
            <li>Zero local GPU or storage load</li>
          </ul>
        {/if}
      </section>

      {#if !embedded}
        <div class="sheet-footer">
          {#if adjustMode && onCancel}
            <button class="ghost-btn" onclick={onCancel} disabled={busy}>Close</button>
          {:else}
            <button class="ghost-btn" onclick={() => submitClientOnly(false)} disabled={busy}>
              Skip for Now
            </button>
          {/if}
          <button class="apple-primary" onclick={() => submitClientOnly(true)} disabled={busy}>
            {busy ? "Starting…" : "Connect to My Devices"}
          </button>
        </div>
      {/if}
    {/if}
  </div>
</div>

<style>
  .onboard-embedded {
    width: 100%;
  }

  .onboard-embedded-inner {
    width: 100%;
    display: flex;
    flex-direction: column;
    align-items: stretch;
    gap: 12px;
    color: var(--text);
  }

  .embedded-pill {
    align-self: flex-start;
    margin-bottom: 0;
  }

  .value-big.amber {
    color: var(--amber);
  }

  .rec-tag.warn {
    color: var(--amber);
    background: rgba(217, 119, 6, 0.14);
  }

  .slider-track-box {
    position: relative;
    display: flex;
    align-items: center;
    height: 22px;
  }

  .rec-max-marker {
    position: absolute;
    left: calc(10px + (100% - 20px) * var(--rec-frac, 0.75));
    top: 50%;
    height: 12px;
    width: 2px;
    border-radius: 999px;
    background: var(--text);
    opacity: 0.45;
    transform: translate(-50%, -50%);
    pointer-events: none;
    z-index: 2;
  }

  .tick-rec {
    color: var(--text-secondary);
  }

  .card-note.warn-note {
    color: var(--amber);
  }

  .storage-divider {
    height: 1px;
    background: var(--onboard-divider);
    margin: 2px 0;
  }

  .storage-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }

  .storage-info {
    min-width: 0;
    flex: 1;
    display: flex;
    flex-direction: column;
    gap: 3px;
  }

  .storage-label {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    font-size: 13px;
    font-weight: 600;
    color: var(--onboard-text-strong);
  }

  .storage-path {
    font-size: 11.5px;
    color: var(--onboard-text-secondary);
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .storage-actions {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
  }

  .storage-btn {
    padding: 5px 11px;
    font-size: 12px;
    border-radius: 8px;
    white-space: nowrap;
  }

  .embedded-footer {
    margin-top: 2px;
    padding-top: 10px;
    border-top: 1px solid var(--border);
  }

  .embedded-hint {
    font-size: 12px;
    color: var(--text-secondary);
  }

  .step-left-actions {
    display: inline-flex;
    align-items: center;
    gap: 6px;
  }

  .onboard-backdrop {
    position: fixed;
    inset: 0;
    z-index: 60;
    background: var(--onboard-backdrop);
    backdrop-filter: blur(22px);
    -webkit-backdrop-filter: blur(22px);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 20px;
  }

  .onboard-sheet {
    width: 100%;
    max-width: 540px;
    background: var(--onboard-sheet-bg);
    border: 1px solid var(--onboard-sheet-border);
    border-radius: 18px;
    padding: 28px 28px 22px;
    box-shadow: var(--onboard-sheet-shadow);
    display: flex;
    flex-direction: column;
    align-items: center;
    gap: 14px;
    color: var(--onboard-text);
  }

  .emblem {
    width: 56px;
    height: 56px;
    border-radius: 14px;
    background: #ffffff;
    border: 1px solid rgba(0, 0, 0, 0.08);
    display: flex;
    align-items: center;
    justify-content: center;
    box-shadow: 0 6px 20px rgba(0, 0, 0, 0.12);
    padding: 6px;
  }

  .emblem-logo {
    width: 100%;
    height: 100%;
    object-fit: contain;
    display: block;
    user-select: none;
    pointer-events: none;
  }

  .eyebrow {
    font-size: 11px;
    font-weight: 600;
    letter-spacing: 0.14em;
    color: var(--onboard-text-muted);
    margin-top: -4px;
  }

  h1 {
    margin: 0;
    font-size: 26px;
    font-weight: 650;
    letter-spacing: -0.025em;
    text-align: center;
    color: var(--onboard-text-strong);
  }

  .hw-pill {
    font-size: 12px;
    color: var(--onboard-text-secondary);
    background: var(--onboard-pill-bg);
    border: 1px solid var(--onboard-pill-border);
    border-radius: 999px;
    padding: 5px 14px;
    margin-bottom: 4px;
  }

  .slider-card,
  .client-card {
    width: 100%;
    background: var(--onboard-card-bg);
    border: 1px solid var(--onboard-card-border);
    border-radius: 14px;
    padding: 16px 18px;
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .name-card {
    padding: 12px 16px;
  }

  .name-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }

  .client-name-row {
    margin: 8px 0 10px;
  }

  .name-label-col {
    min-width: 0;
  }

  .name-input {
    width: 210px;
    max-width: 100%;
    padding: 7px 10px;
    border-radius: 8px;
    border: 1px solid var(--onboard-card-border);
    background: var(--onboard-pill-bg);
    color: var(--onboard-text-strong);
    font-size: 13px;
    font-weight: 500;
  }

  .name-input:focus {
    outline: 2px solid #0a84ff;
    outline-offset: 1px;
  }

  .tor-card {
    border-color: var(--onboard-tor-border);
    background: var(--onboard-tor-bg);
  }

  .tor-badge {
    color: var(--onboard-tor-text);
    background: var(--pop-tor-bg);
    border-color: var(--pop-tor-border);
  }

  .card-top {
    display: flex;
    justify-content: space-between;
    align-items: flex-start;
    gap: 12px;
  }

  .card-title {
    font-size: 15px;
    font-weight: 600;
    color: var(--onboard-text-strong);
    margin-bottom: 2px;
  }

  .card-question {
    font-size: 13px;
    color: var(--onboard-text-secondary);
  }

  .value-col {
    display: flex;
    flex-direction: column;
    align-items: flex-end;
    flex-shrink: 0;
    gap: 3px;
  }

  .value-big {
    font-size: 18px;
    font-weight: 650;
    color: var(--accent);
    font-variant-numeric: tabular-nums;
  }

  .rec-tag {
    font-size: 10px;
    color: var(--onboard-text-secondary);
    background: var(--onboard-pill-bg);
    padding: 2px 7px;
    border-radius: 999px;
  }

  .slider-wrap {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  input[type="range"] {
    -webkit-appearance: none;
    appearance: none;
    width: 100%;
    height: 6px;
    border-radius: 999px;
    outline: none;
    cursor: pointer;
    position: relative;
    z-index: 1;
  }

  input[type="range"]::-webkit-slider-thumb {
    -webkit-appearance: none;
    appearance: none;
    width: 20px;
    height: 20px;
    border-radius: 50%;
    background: #ffffff;
    box-shadow: 0 2px 8px rgba(0, 0, 0, 0.35);
    border: 0.5px solid rgba(0, 0, 0, 0.15);
    cursor: grab;
  }

  .ticks {
    display: flex;
    justify-content: space-between;
    font-size: 11px;
    color: var(--onboard-text-muted);
    font-variant-numeric: tabular-nums;
  }

  .ticks span.active {
    color: var(--onboard-text-strong);
    font-weight: 600;
  }

  .card-note {
    margin: 0;
    font-size: 12px;
    color: var(--onboard-text-muted);
  }

  .client-sub {
    margin: -4px 0 4px;
    font-size: 14px;
    color: var(--onboard-text-secondary);
    text-align: center;
    max-width: 420px;
  }

  .client-top {
    display: flex;
    justify-content: space-between;
    align-items: center;
    gap: 10px;
  }

  .client-hw {
    font-size: 14px;
    font-weight: 600;
    color: var(--onboard-text-strong);
  }

  .client-badge {
    font-size: 11px;
    font-weight: 600;
    color: var(--onboard-client-badge-text);
    background: var(--onboard-client-badge-bg);
    border: 1px solid var(--onboard-client-badge-border);
    border-radius: 999px;
    padding: 3px 10px;
    flex-shrink: 0;
  }

  .client-explain {
    margin: 0;
    font-size: 13.5px;
    line-height: 1.5;
    color: var(--onboard-text-secondary);
  }

  .client-checks {
    list-style: none;
    margin: 0;
    padding: 0;
    display: flex;
    flex-direction: column;
    gap: 6px;
    font-size: 13px;
    color: var(--onboard-text-secondary);
  }

  .client-checks li {
    position: relative;
    padding-left: 16px;
  }

  .client-checks li::before {
    content: "";
    position: absolute;
    left: 2px;
    top: 7px;
    width: 6px;
    height: 6px;
    border-radius: 50%;
    background: var(--accent);
  }

  .sheet-footer {
    width: 100%;
    display: flex;
    justify-content: space-between;
    align-items: center;
    margin-top: 6px;
    padding-top: 12px;
    border-top: 1px solid var(--onboard-divider);
  }

  .ghost-btn {
    background: transparent;
    border: none;
    color: var(--onboard-text-muted);
    font-size: 13px;
    padding: 8px 4px;
    cursor: pointer;
  }

  .ghost-btn:hover:not(:disabled) {
    color: var(--onboard-text-strong);
  }

  .apple-primary {
    background: var(--accent);
    color: #ffffff;
    border: none;
    border-radius: 9px;
    padding: 9px 20px;
    font-size: 13.5px;
    font-weight: 600;
    cursor: pointer;
    box-shadow: 0 2px 10px rgba(10, 132, 255, 0.35);
  }

  .apple-primary:hover:not(:disabled) {
    background: var(--accent-hover);
  }

  .apple-primary:disabled,
  .ghost-btn:disabled {
    opacity: 0.55;
    cursor: default;
  }

  .choice-stack {
    width: 100%;
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .choice-card {
    width: 100%;
    text-align: left;
    background: var(--onboard-card-bg);
    border: 1px solid var(--onboard-card-border);
    border-radius: 14px;
    padding: 14px 16px;
    display: flex;
    flex-direction: column;
    gap: 6px;
    cursor: pointer;
    transition: border-color 140ms ease, background 140ms ease, transform 120ms ease;
    color: var(--onboard-text);
  }

  button.choice-card:hover:not(:disabled) {
    border-color: var(--accent);
    transform: translateY(-1px);
  }

  .choice-card:focus-visible,
  .choice-card-hit:focus-visible,
  .choice-link:focus-visible {
    outline: 2px solid var(--accent);
    outline-offset: 2px;
  }

  .choice-card:disabled {
    opacity: 0.55;
    cursor: default;
    transform: none;
  }

  .choice-featured {
    border-color: color-mix(in srgb, var(--accent) 45%, var(--onboard-card-border));
  }

  .choice-local {
    padding: 0;
    gap: 0;
    cursor: default;
  }

  .choice-local:has(.choice-card-hit:hover:not(:disabled)) {
    border-color: var(--accent);
  }

  .onboard-error {
    width: 100%;
    box-sizing: border-box;
    padding: 10px 12px;
    border-radius: 10px;
    font-size: 12.5px;
    line-height: 1.4;
    color: var(--danger, #e5484d);
    background: color-mix(in srgb, var(--danger, #e5484d) 12%, transparent);
    border: 1px solid color-mix(in srgb, var(--danger, #e5484d) 36%, transparent);
    text-align: left;
  }

  .choice-card-hit {
    width: 100%;
    text-align: left;
    background: transparent;
    border: none;
    padding: 14px 16px 10px;
    display: flex;
    flex-direction: column;
    gap: 6px;
    cursor: pointer;
    color: inherit;
    border-radius: 14px 14px 0 0;
  }

  .choice-card-hit:disabled {
    opacity: 0.55;
    cursor: default;
  }

  .choice-subaction {
    border-top: 1px solid var(--onboard-divider);
    padding: 8px 16px 10px;
    display: flex;
    justify-content: flex-start;
  }

  .choice-link {
    background: transparent;
    border: none;
    padding: 0;
    font-size: 12px;
    font-weight: 500;
    color: var(--accent);
    cursor: pointer;
  }

  .choice-link:hover:not(:disabled) {
    text-decoration: underline;
  }

  .choice-top {
    width: 100%;
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
  }

  .choice-title {
    font-size: 15px;
    font-weight: 600;
    color: var(--onboard-text-strong);
  }

  .choice-badge {
    font-size: 11px;
    font-weight: 600;
    padding: 2px 9px;
    border-radius: 999px;
    color: var(--onboard-text-secondary);
    background: var(--onboard-pill-bg);
    border: 1px solid var(--onboard-pill-border);
    white-space: nowrap;
  }

  .choice-badge.public {
    color: var(--accent);
    border-color: color-mix(in srgb, var(--accent) 40%, var(--onboard-pill-border));
  }

  .choice-badge.private {
    color: var(--onboard-client-badge-text);
    background: var(--onboard-client-badge-bg);
    border-color: var(--onboard-client-badge-border);
  }

  .choice-desc {
    margin: 0;
    font-size: 13px;
    line-height: 1.45;
    color: var(--onboard-text-secondary);
  }

  .choose-footer {
    width: 100%;
    display: flex;
    justify-content: center;
    padding-top: 4px;
  }

  .choose-footnote {
    font-size: 12px;
    color: var(--onboard-text-muted);
    text-align: center;
  }
</style>
