<script lang="ts">
  import lucidLogo from "../../src-tauri/icons/128x128@2x.png";
  import type { DaemonStatus, HardwareCapability } from "./api";

  interface Props {
    hardware: HardwareCapability;
    status: DaemonStatus;
    busy: boolean;
    adjustMode?: boolean;
    onComplete: (args: {
      sharing_enabled: boolean;
      memory_budget_bytes: number | null;
      disk_budget_bytes: number | null;
      device_name: string | null;
      open_pairing?: boolean;
    }) => Promise<void> | void;
    onCancel?: () => void;
  }

  const GIB = 1024 ** 3;
  const TIB = 1024 ** 4;

  let { hardware, status, busy, adjustMode = false, onComplete, onCancel }: Props = $props();

  const torActive = $derived(Boolean(status.tor_socks5_active));
  const canContribute = $derived(
    !torActive && (hardware.can_contribute ?? hardware.gpu_backend !== "cpu")
  );
  const isDiscreteGpu = $derived(
    hardware.gpu_backend !== "metal" &&
      hardware.gpu_backend !== "cpu" &&
      (hardware.gpu_vram_bytes ?? 0) > 0
  );

  const totalPoolBytes = $derived(
    isDiscreteGpu ? (hardware.gpu_vram_bytes ?? hardware.total_memory_bytes) : hardware.total_memory_bytes
  );
  const totalPoolGb = $derived(Math.max(1, Math.round(totalPoolBytes / GIB)));
  const maxMemGb = $derived(
    Math.max(
      1,
      Math.floor(
        (hardware.max_memory_budget_bytes ?? Math.floor(totalPoolBytes * 0.75)) / GIB
      )
    )
  );
  const recommendedMemGb = $derived(
    Math.min(
      maxMemGb,
      Math.max(
        1,
        Math.round(
          (hardware.recommended_memory_budget_bytes ?? Math.floor(totalPoolBytes * 0.5)) / GIB
        )
      )
    )
  );

  const freeDiskBytes = $derived(hardware.free_disk_bytes ?? 0);
  const maxDiskGb = $derived(
    Math.max(
      0,
      Math.floor((hardware.max_disk_budget_bytes ?? Math.max(0, freeDiskBytes - 20 * GIB)) / GIB)
    )
  );
  const recommendedDiskGb = $derived(
    Math.min(
      maxDiskGb,
      Math.round((hardware.recommended_disk_budget_bytes ?? Math.min(maxDiskGb * GIB, 100 * GIB)) / GIB)
    )
  );

  const initialMemGb = () => {
    if (status.cluster_helper_budget_bytes && status.cluster_helper_budget_bytes > 0) {
      return Math.min(maxMemGb, Math.max(0, Math.round(status.cluster_helper_budget_bytes / GIB)));
    }
    return recommendedMemGb;
  };
  const initialDiskGb = () => {
    if (status.disk_budget_bytes !== undefined && status.disk_budget_bytes !== null) {
      return Math.min(maxDiskGb, Math.max(0, Math.round(status.disk_budget_bytes / GIB)));
    }
    return recommendedDiskGb;
  };

  let memoryGb = $state(0);
  let diskGb = $state(0);
  let deviceNameDraft = $state("");
  let initialized = $state(false);

  $effect(() => {
    if (!initialized) {
      memoryGb = initialMemGb();
      diskGb = initialDiskGb();
      deviceNameDraft = (status.device_name ?? hardware.device_name ?? "This Device").trim();
      initialized = true;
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
    const chip = hardware.gpu_name ?? (hardware.gpu_backend === "metal" ? "Apple Silicon" : `${hardware.cpu_cores}-core CPU`);
    const memPart = isDiscreteGpu
      ? `${totalPoolGb} GB VRAM`
      : `${Math.round(hardware.total_memory_bytes / GIB)} GB Memory`;
    const diskPart = freeDiskBytes > 0 ? ` · ${formatStorageLabel(freeDiskBytes)} Free` : "";
    return `${chip} · ${memPart}${diskPart}`;
  });

  const memPercent = $derived(maxMemGb > 0 ? Math.min(100, Math.round((memoryGb / maxMemGb) * 100)) : 0);
  const diskStep = $derived(maxDiskGb >= 500 ? 10 : maxDiskGb >= 100 ? 5 : 1);
  const diskPercent = $derived(maxDiskGb > 0 ? Math.min(100, Math.round((diskGb / maxDiskGb) * 100)) : 0);
  const leavesGb = $derived(Math.max(0, totalPoolGb - memoryGb));
  const isRecommendedMem = $derived(memoryGb === recommendedMemGb);
  const deviceLabel = $derived(
    deviceNameDraft.trim() || status.device_name || hardware.device_name || "This Device"
  );

  async function submitShare() {
    const sharing = memoryGb > 0;
    await onComplete({
      sharing_enabled: sharing,
      memory_budget_bytes: sharing ? memoryGb * GIB : null,
      disk_budget_bytes: diskGb * GIB,
      device_name: torActive ? null : deviceLabel,
    });
  }

  async function submitClientOnly(openPairing: boolean) {
    await onComplete({
      sharing_enabled: false,
      memory_budget_bytes: null,
      disk_budget_bytes: 0,
      device_name: torActive ? null : deviceLabel,
      open_pairing: openPairing,
    });
  }
</script>

<div class="onboard-backdrop">
  <div class="onboard-sheet">
    <div class="emblem" aria-hidden="true">
      <img class="emblem-logo" src={lucidLogo} alt="" width="44" height="44" />
    </div>

    {#if canContribute}
      <div class="eyebrow">LUCID</div>
      <h1>{adjustMode ? "Adjust your comfort level." : "Share what feels comfortable."}</h1>
      <div class="hw-pill">{hardwarePill}</div>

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
            disabled={busy}
          />
        </div>
      </section>

      <section class="slider-card">
        <div class="card-top">
          <div>
            <div class="card-title">{isDiscreteGpu ? "Graphics Memory" : "Memory"}</div>
            <div class="card-question">
              How much of your {totalPoolGb} GB {isDiscreteGpu ? "graphics memory" : "memory"} can LUCID use?
            </div>
          </div>
          <div class="value-col">
            <span class="value-big">{formatGb(memoryGb)}</span>
            {#if isRecommendedMem}
              <span class="rec-tag">Recommended</span>
            {/if}
          </div>
        </div>

        <div class="slider-wrap">
          <input
            type="range"
            min="0"
            max={maxMemGb}
            step="1"
            bind:value={memoryGb}
            disabled={busy}
            style={`--pct: ${memPercent}%`}
            aria-label="Memory budget in gigabytes"
          />
          <div class="ticks">
            <span>0 GB</span>
            <span>{Math.round(maxMemGb / 3)} GB</span>
            <span class:active={isRecommendedMem}>{Math.round((maxMemGb * 2) / 3)} GB</span>
            <span>{maxMemGb} GB max</span>
          </div>
        </div>

        <p class="card-note">
          {#if memoryGb === 0}
            Sharing is off — this device will run in Chat &amp; Client Mode only.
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
            <span class="value-big">{formatGb(diskGb)}</span>
          </div>
        </div>

        <div class="slider-wrap">
          <input
            type="range"
            min="0"
            max={Math.max(1, maxDiskGb)}
            step={diskStep}
            bind:value={diskGb}
            disabled={busy || maxDiskGb === 0}
            style={`--pct: ${diskPercent}%`}
            aria-label="Disk budget in gigabytes"
          />
          <div class="ticks">
            <span>0 GB</span>
            {#if maxDiskGb >= 50}
              <span>{formatGb(Math.round(maxDiskGb / 3))}</span>
              <span>{formatGb(Math.round((maxDiskGb * 2) / 3))}</span>
            {/if}
            <span>{formatGb(maxDiskGb)}</span>
          </div>
        </div>

        <p class="card-note">
          {#if diskGb === 0}
            Helper-only storage — LUCID won’t save model files on this disk.
          {:else}
            Used only for local AI models. Clear or change anytime.
          {/if}
        </p>
      </section>

      <div class="sheet-footer">
        {#if adjustMode && onCancel}
          <button class="ghost-btn" onclick={onCancel} disabled={busy}>Cancel</button>
        {:else}
          <button class="ghost-btn" onclick={() => submitClientOnly(false)} disabled={busy}>
            Just use Chat (don’t share)
          </button>
        {/if}
        <button class="apple-primary" onclick={submitShare} disabled={busy}>
          {busy ? "Setting up…" : adjustMode ? "Save Changes" : "Continue"}
        </button>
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
        This {hardware.os === "macos" ? "Mac" : "computer"} will connect to your other devices instead of hosting models locally.
      </p>

      <section class="client-card">
        <div class="client-top">
          <div class="client-hw">{hardwarePill}</div>
          <span class="client-badge">Client Mode</span>
        </div>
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
        <p class="client-explain">
          {hardware.contribute_reason ??
            "This computer doesn't have enough graphics memory to host AI models smoothly — so LUCID won't slow it down by asking it to share."}
        </p>
        <ul class="client-checks">
          <li>Instant access to models on your other devices</li>
          <li>Zero local GPU or storage load</li>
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
          {busy ? "Starting…" : "Connect to My Devices"}
        </button>
      </div>
    {/if}
  </div>
</div>

<style>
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
    background: linear-gradient(
      to right,
      var(--accent) 0%,
      var(--accent) var(--pct, 50%),
      var(--onboard-track-bg) var(--pct, 50%),
      var(--onboard-track-bg) 100%
    );
    outline: none;
    cursor: pointer;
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
</style>
