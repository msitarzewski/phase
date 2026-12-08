<script lang="ts">
  import { lumenApi, type LumenStatus } from "./lumenClient";

  interface Props {
    status: LumenStatus;
    onStatus: (status: LumenStatus) => void;
    disabled?: boolean;
    chatImageToolEnabled?: boolean;
    onToggleChatImageTool?: (enabled: boolean) => void;
    onManageModels?: () => void;
  }

  let {
    status,
    onStatus,
    disabled = false,
    chatImageToolEnabled = false,
    onToggleChatImageTool,
    onManageModels,
  }: Props = $props();

  let busyAction = $state<"budget" | "runtime" | "share" | null>(null);
  let error = $state("");

  const isBusy = $derived(busyAction !== null || disabled);
  const readyForChat = $derived(status.configured && status.models.length > 0);
  const budgetOptions = $derived(
    Array.from(new Set([4, 8, 12, 16, 24, 32, 48, 64, 96, 128, 256, status.max_vram_gib])).sort(
      (a, b) => a - b
    )
  );

  async function setBudget(value: string) {
    busyAction = "budget";
    error = "";
    try {
      onStatus(await lumenApi.setBudget(Number(value)));
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      busyAction = null;
    }
  }

  async function shareImages(enabled: boolean) {
    busyAction = "share";
    error = "";
    try {
      onStatus(await lumenApi.shareImages(enabled));
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      busyAction = null;
    }
  }

  async function installRuntime() {
    busyAction = "runtime";
    error = "";
    try {
      onStatus(await lumenApi.installRuntime());
    } catch (e) {
      error = e instanceof Error ? e.message : String(e);
    } finally {
      busyAction = null;
    }
  }
</script>

<div class="lumen-settings">
  {#if error}
    <div class="lumen-alert" role="alert">{error}</div>
  {/if}

  <!-- Runtime & Memory -->
  <section class="hig-group" aria-labelledby="lumen-runtime-heading">
    <div class="hig-group-header">
      <h3 id="lumen-runtime-heading">Image Engine</h3>
      <span class="hig-pill" class:ready={status.configured} class:warn={!status.configured}>
        {status.managed_runtime
          ? "Managed Runtime Ready"
          : status.configured
            ? "Operator Runtime Ready"
            : "Setup Required"}
      </span>
    </div>

    <div class="hig-card">
      <div class="hig-row">
        <div class="hig-row-copy">
          <div class="hig-row-title">Local Image Runtime</div>
          <div class="hig-row-desc">
            {#if status.managed_runtime}
              Verified pinned <span class="mono">stable-diffusion.cpp</span> runtime installed for local generation.
            {:else if status.configured}
              Operator-pinned developer runtime is configured on this device.
            {:else if status.managed_runtime_available}
              Downloads and verifies the pinned <span class="mono">stable-diffusion.cpp</span> release for local generation.
            {:else}
              {status.managed_runtime_unavailable_reason ??
                "No pinned managed runtime is available for this platform."}
            {/if}
          </div>
        </div>
        {#if status.managed_runtime_available}
          <button
            type="button"
            class="hig-btn"
            class:primary={!status.configured}
            class:verified={Boolean(status.managed_runtime)}
            title={status.managed_runtime ? "Runtime verified — click to re-verify" : undefined}
            disabled={isBusy}
            onclick={installRuntime}
          >
            {#if busyAction === "runtime"}
              {status.managed_runtime ? "Verifying…" : "Installing…"}
            {:else if status.managed_runtime}
              <svg class="verified-ico" viewBox="0 0 16 16" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
                <path d="m3.5 8.5 3 3 6-6.5" />
              </svg>
              <span>Verified</span>
            {:else}
              Install Runtime
            {/if}
          </button>
        {/if}
      </div>

      <div class="hig-divider"></div>

      <div class="hig-row">
        <div class="hig-row-copy">
          <label class="hig-row-title" for="lumen-vram-budget">Per-Device VRAM Limit</label>
          <div class="hig-row-desc">
            Headroom reserved through LUCID’s shared GPU scheduler. Larger models may need 24 GiB or more.
          </div>
        </div>
        <select
          id="lumen-vram-budget"
          class="hig-select"
          value={status.max_vram_gib}
          disabled={isBusy}
          onchange={(event) => void setBudget(event.currentTarget.value)}
        >
          {#each budgetOptions as budget (budget)}
            <option value={budget}>{budget} GiB</option>
          {/each}
        </select>
      </div>

      {#if onToggleChatImageTool}
        <div class="hig-divider"></div>

        <div class="hig-row">
          <div class="hig-row-copy">
            <div class="hig-row-title" id="lumen-chat-tool-label">Allow Chat to Generate Images</div>
            <div class="hig-row-desc">
              {#if readyForChat}
                Lets chat models request an image with your approval during a conversation.
              {:else if status.configured}
                Enabled for chat once you add an image model in Models → Images.
              {:else}
                Install the runtime above and add an image model in Models → Images to generate images in chat.
              {/if}
            </div>
          </div>
          <button
            type="button"
            role="switch"
            class="hig-switch"
            class:on={chatImageToolEnabled}
            aria-checked={chatImageToolEnabled}
            aria-labelledby="lumen-chat-tool-label"
            disabled={isBusy}
            onclick={() => onToggleChatImageTool?.(!chatImageToolEnabled)}
          >
            <span class="hig-switch-knob"></span>
          </button>
        </div>
      {/if}
    </div>
  </section>

  <!-- Image Models Link -->
  <section class="hig-group" aria-labelledby="lumen-models-heading">
    <div class="hig-group-header">
      <h3 id="lumen-models-heading">Image Models</h3>
      <span class="hig-pill" class:ready={status.models.length > 0}>
        {status.models.length === 0
          ? "None installed"
          : `${status.models.length} installed`}
      </span>
    </div>

    <div class="hig-card">
      <div class="hig-row">
        <div class="hig-row-copy">
          <div class="hig-row-title">Local Image Models</div>
          <div class="hig-row-desc">
            {#if status.models.length === 0}
              Download verified image models alongside your text models in the Models manager.
            {:else if status.models.length === 1}
              1 model ready: {status.models[0].alias}.
            {:else}
              {status.models.length} models ready: {status.models.map((m) => m.alias).join(", ")}.
            {/if}
          </div>
        </div>
        {#if onManageModels}
          <button
            type="button"
            class="hig-btn"
            class:primary={status.configured && status.models.length === 0}
            disabled={isBusy}
            onclick={onManageModels}
          >
            Manage Models…
          </button>
        {/if}
      </div>
    </div>
  </section>

  <!-- Trusted Circle Sharing -->
  <section class="hig-group" aria-labelledby="lumen-sharing-heading">
    <div class="hig-group-header">
      <h3 id="lumen-sharing-heading">Trusted Circle Sharing</h3>
      {#if status.distributed_ready}
        <span class="hig-pill ready">Distributed Ready</span>
      {/if}
    </div>

    <div class="hig-card">
      <div class="hig-row">
        <div class="hig-row-copy">
          <div class="hig-row-title" id="lumen-share-label">Share Image GPU Capacity</div>
          <div class="hig-row-desc">
            Separate from text inference. Accepts image jobs only from enrolled Trusted Circle peers when Cluster mode is on.
          </div>
        </div>
        <button
          type="button"
          role="switch"
          class="hig-switch"
          class:on={Boolean(status.share_images)}
          aria-checked={Boolean(status.share_images)}
          aria-labelledby="lumen-share-label"
          disabled={isBusy || !status.helper_configured}
          onclick={() => void shareImages(!status.share_images)}
        >
          <span class="hig-switch-knob"></span>
        </button>
      </div>

      {#if !status.helper_configured || !status.cluster_enabled}
        <div class="hig-divider"></div>
        <div class="sharing-notes">
          {#if !status.helper_configured}
            <div class="hig-footnote">
              Distributed image helpers require separately qualified operator-provisioned components; executable changes are locked here.
            </div>
          {/if}
          {#if !status.cluster_enabled}
            <div class="hig-footnote">
              Enable Cluster mode in Trusted Circle settings before remote image jobs can be accepted.
            </div>
          {/if}
        </div>
      {/if}
    </div>
  </section>
</div>

<style>
  .lumen-settings {
    display: flex;
    flex-direction: column;
    gap: 16px;
    text-align: left;
  }

  .lumen-alert {
    padding: 9px 12px;
    border-radius: 10px;
    font-size: 12.5px;
    line-height: 1.4;
    background: var(--hud-err-bg);
    border: 1px solid var(--hud-err-border);
    color: var(--hud-err-text);
  }

  .hig-group {
    display: flex;
    flex-direction: column;
    gap: 7px;
  }

  .hig-group-header {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    padding: 0 2px;
  }

  .hig-group-header h3 {
    margin: 0;
    font-size: 12px;
    font-weight: 600;
    text-transform: uppercase;
    letter-spacing: 0.04em;
    color: var(--text-secondary);
  }

  .hig-pill {
    font-size: 11px;
    font-weight: 600;
    padding: 2px 8px;
    border-radius: 999px;
    background: var(--bg-subtle);
    color: var(--text-secondary);
  }

  .hig-pill.ready {
    background: rgba(40, 167, 69, 0.14);
    color: var(--green);
  }

  .hig-pill.warn {
    background: rgba(217, 119, 6, 0.14);
    color: var(--amber);
  }

  .hig-card {
    background: var(--bg-subtle);
    border: 1px solid var(--border);
    border-radius: 12px;
    padding: 12px 14px;
    display: flex;
    flex-direction: column;
    gap: 11px;
  }

  .hig-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 16px;
  }

  .hig-row-copy {
    min-width: 0;
    flex: 1;
    display: flex;
    flex-direction: column;
    gap: 2px;
  }

  .hig-row-title {
    font-size: 13px;
    font-weight: 600;
    color: var(--text);
  }

  .hig-row-desc {
    font-size: 12px;
    line-height: 1.42;
    color: var(--text-secondary);
  }

  .hig-divider {
    height: 1px;
    background: var(--border);
  }

  .hig-btn {
    flex-shrink: 0;
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 6px 12px;
    font-size: 12.5px;
    border-radius: 8px;
    white-space: nowrap;
  }

  .hig-btn.verified {
    background: rgba(40, 167, 69, 0.14);
    border-color: rgba(40, 167, 69, 0.3);
    color: var(--green);
  }

  .hig-btn.verified:hover:not(:disabled) {
    background: rgba(40, 167, 69, 0.22);
  }

  .verified-ico {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
  }

  .hig-select {
    flex-shrink: 0;
    padding: 6px 10px;
    border: 1px solid var(--border);
    border-radius: 8px;
    background: var(--bg-elevated);
    color: var(--text);
    font: inherit;
    font-size: 12.5px;
    outline: none;
  }

  .hig-select:focus {
    border-color: var(--accent);
    box-shadow: 0 0 0 3px rgba(0, 113, 227, 0.18);
  }

  .hig-switch {
    flex-shrink: 0;
    width: 40px;
    height: 24px;
    border-radius: 999px;
    border: none;
    background: var(--pop-switch-off);
    padding: 2px;
    position: relative;
    cursor: pointer;
    transition: background 0.16s ease, opacity 0.16s ease;
  }

  .hig-switch:hover:not(:disabled) {
    background: var(--pop-switch-off);
    filter: brightness(0.95);
  }

  .hig-switch.on,
  .hig-switch.on:hover:not(:disabled) {
    background: var(--green);
  }

  .hig-switch-knob {
    display: block;
    width: 20px;
    height: 20px;
    border-radius: 50%;
    background: #ffffff;
    box-shadow: 0 1px 3px rgba(0, 0, 0, 0.28);
    transform: translateX(0);
    transition: transform 0.16s ease;
  }

  .hig-switch.on .hig-switch-knob {
    transform: translateX(16px);
  }

  .hig-footnote {
    font-size: 11.5px;
    line-height: 1.4;
    color: var(--text-secondary);
    flex: 1;
    min-width: 180px;
  }

  .sharing-notes {
    display: flex;
    flex-direction: column;
    gap: 5px;
  }
</style>
