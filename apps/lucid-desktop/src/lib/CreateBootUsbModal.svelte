<script lang="ts">
  import { onDestroy, onMount } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import {
    bootUsbCanFlash,
    lucidApi,
    type BootImageInspection,
    type BootUsbProgressEvent,
    type BootUsbWriteResult,
    type LocalBootImageCandidate,
    type UsbDriveInfo,
  } from "./api";
  import { formatBytes } from "./format";

  interface Props {
    onClose: () => void;
  }

  let { onClose }: Props = $props();

  let image = $state<BootImageInspection | null>(null);
  let candidates = $state<LocalBootImageCandidate[]>([]);
  let drives = $state<UsbDriveInfo[]>([]);
  let selectedDevice = $state<string>("");
  let allowLarge = $state(false);
  let ejectAfter = $state(true);
  let confirmInput = $state("");

  let loadingDrives = $state(false);
  let inspectingImage = $state(false);
  let writing = $state(false);
  let downloading = $state(false);
  let busy = $derived(writing || inspectingImage || downloading);
  let progress = $state<BootUsbProgressEvent | null>(null);
  let writeResult = $state<BootUsbWriteResult | null>(null);
  let imageError = $state<string | null>(null);
  let errorMsg = $state<string | null>(null);

  let unlistenProgress: (() => void) | null = null;
  let pollTimer: ReturnType<typeof setInterval> | null = null;

  let selectedDrive = $derived(
    drives.find((d) => d.device === selectedDevice) ?? null,
  );
  let driveTooSmall = $derived(
    Boolean(image && selectedDrive && selectedDrive.size_bytes < image.size_bytes),
  );
  let canFlash = $derived(
    bootUsbCanFlash(image, selectedDrive, confirmInput, busy),
  );

  async function refreshDrives(silent = false) {
    if (busy) return;
    if (!silent) loadingDrives = true;
    try {
      const list = await lucidApi.listBootUsbDrives(allowLarge);
      drives = list;
      if (selectedDevice && !list.some((d) => d.device === selectedDevice)) {
        selectedDevice = "";
        confirmInput = "";
      } else if (!selectedDevice && list.length === 1) {
        selectedDevice = list[0].device;
      }
    } catch (err) {
      if (!silent) {
        errorMsg = err instanceof Error ? err.message : String(err);
      }
    } finally {
      if (!silent) loadingDrives = false;
    }
  }

  async function loadCandidates() {
    try {
      candidates = await lucidApi.discoverLocalBootImages();
    } catch {
      candidates = [];
    }
  }

  async function loadImage(source: "choose" | "download" | LocalBootImageCandidate) {
    if (busy) return;
    imageError = null;
    errorMsg = null;
    writeResult = null;
    confirmInput = "";
    downloading = source === "download";
    inspectingImage = !downloading;
    progress = downloading
      ? { stage: "download", message: "Contacting Phase Boot…", percent: 0 }
      : null;
    if (downloading) image = null;
    try {
      const selected = source === "download"
        ? await lucidApi.downloadVerifiedBootImage()
        : source === "choose"
          ? await lucidApi.pickBootUsbImage()
          : await lucidApi.inspectBootUsbImage(source.path);
      if (selected) {
        image = selected;
        imageError = selected.error;
      }
    } catch (err) {
      image = null;
      imageError = err instanceof Error ? err.message : String(err);
    } finally {
      inspectingImage = false;
      downloading = false;
    }
  }

  function handleSelectDrive(device: string) {
    if (busy) return;
    if (selectedDevice !== device) {
      selectedDevice = device;
      confirmInput = "";
      errorMsg = null;
      writeResult = null;
    }
  }

  async function handleFlash() {
    if (!canFlash || !image || !selectedDrive) return;
    errorMsg = null;
    writeResult = null;
    writing = true;
    progress = {
      stage: "validating",
      message: "Validating GPT UEFI image and target USB drive…",
      percent: 10,
    };
    try {
      const res = await lucidApi.writeBootUsbImage({
        imagePath: image.path,
        expectedSha256: image.sha256,
        device: selectedDrive.device,
        confirmShortId: confirmInput.trim(),
        allowLarge,
        ejectAfter,
      });
      writeResult = res;
      confirmInput = "";
    } catch (err) {
      errorMsg = err instanceof Error ? err.message : String(err);
    } finally {
      writing = false;
    }
    if (writeResult) await refreshDrives(true);
  }

  function handleBackdropClick(event: MouseEvent) {
    if (busy) return;
    if (event.target === event.currentTarget) {
      onClose();
    }
  }

  function handleKeydown(event: KeyboardEvent) {
    if (event.key === "Escape" && !busy) {
      event.stopPropagation();
      onClose();
    }
  }

  onMount(async () => {
    unlistenProgress = await listen<BootUsbProgressEvent>(
      "usb-boot-progress",
      (event) => {
        if (downloading || writing) progress = event.payload;
      },
    );
    await Promise.all([refreshDrives(false), loadCandidates()]);
    pollTimer = setInterval(() => {
      if (!busy) void refreshDrives(true);
    }, 3500);
  });

  onDestroy(() => {
    if (pollTimer) clearInterval(pollTimer);
    if (unlistenProgress) unlistenProgress();
  });
</script>

{#snippet progressBar()}
  {#if progress}
    <div class="usb-progress" role="status">
      <div class="usb-progress-row">
        <span>{progress.message}</span>
        {#if progress.percent !== null}
          <span>{progress.percent}%</span>
        {/if}
      </div>
      <div class="usb-progress-track">
        <div
          class="usb-progress-fill"
          style={`width: ${progress.percent ?? 40}%`}
        ></div>
      </div>
    </div>
  {/if}
{/snippet}

<svelte:window onkeydown={handleKeydown} />

<div class="usb-backdrop" role="presentation" onclick={handleBackdropClick}>
  <div
    class="usb-sheet"
    role="dialog"
    aria-modal="true"
    aria-labelledby="usb-modal-title"
  >
    <header class="usb-header">
      <div>
        <h3 id="usb-modal-title">Create Phase Boot USB</h3>
        <p class="usb-sub">
          Download a signed x86_64 release or choose a trusted local image. Only external USB drives are listed.
        </p>
      </div>
      <button
        type="button"
        class="usb-close"
        onclick={onClose}
        disabled={busy}
        aria-label="Close"
        title={busy ? "Wait for the current operation to finish" : "Close"}
      >
        ✕
      </button>
    </header>

    <div class="usb-body">
      {#if writeResult}
        <section class="usb-success-card">
          <div class="usb-success-title">
            <span class="usb-check">✓</span>
            <span>Bootable USB Readback Verified &amp; Ready</span>
          </div>
          <p class="usb-success-sub">
            Wrote {formatBytes(writeResult.bytes_written)} to <code>{writeResult.device}</code> and verified byte-exact SHA-256 readback.{writeResult.ejected ? " The drive has been safely ejected." : ""}
          </p>
          <div class="usb-hash-box">
            <span class="usb-hash-label">Verified SHA-256</span>
            <code>{writeResult.readback_sha256}</code>
          </div>
          <ol class="usb-next-steps">
            <li>Unplug the USB stick and insert it into the target UEFI PC (64-bit x86_64 or ARM64 matching the image).</li>
            <li>Open the BIOS/UEFI boot menu (typically <strong>F12</strong>, <strong>F11</strong>, <strong>F8</strong>, or <strong>Del</strong>) and select the USB UEFI entry that matches your Secure Boot configuration.</li>
            <li>Phase Boot starts in RAM-only no-write mode — the host's internal disk is never modified.</li>
          </ol>
          <div class="usb-success-actions">
            <button
              type="button"
              class="ghost"
              onclick={() => {
                writeResult = null;
                progress = null;
              }}
            >
              Flash Another USB
            </button>
            <button type="button" class="primary" onclick={onClose}>Done</button>
          </div>
        </section>
      {:else}
        <section class="usb-section">
          <div class="usb-section-head">
            <span class="usb-step">1</span>
            <h4>Boot Image (.img)</h4>
            <button
              type="button"
              class="ghost small"
              onclick={() => void loadImage("choose")}
              disabled={busy}
            >
              {inspectingImage ? "Checking…" : image ? "Change Image…" : "Choose Image…"}
            </button>
            <button
              type="button"
              class="primary small"
              onclick={() => void loadImage("download")}
              disabled={busy}
            >
              {downloading ? "Downloading & Verifying…" : "Download Latest Verified Image"}
            </button>
          </div>

          {#if imageError}
            <div class="usb-error-banner" role="alert">{imageError}</div>
          {/if}
          {#if downloading}
            {@render progressBar()}
          {:else if image}
            <div class="usb-image-card" class:invalid={!image.valid_gpt_uefi}>
              <div class="usb-image-row">
                <strong class="usb-filename">{image.file_name}</strong>
                {#if image.releaseVerified}
                  <span class="usb-badge ok">✓ SHA-256 + Ed25519 verified</span>
                {/if}
                <span class="usb-badge" class:ok={image.valid_gpt_uefi} class:err={!image.valid_gpt_uefi}>
                  {image.valid_gpt_uefi ? "Valid GPT UEFI" : "Invalid Image"}
                </span>
              </div>
              <div class="usb-meta">
                <span>{formatBytes(image.size_bytes)}</span>
                {#if image.partition_label}
                  <span>· ESP: <code>{image.partition_label}</code></span>
                {/if}
              </div>
              {#if image.sha256}
                <div class="usb-sha">
                  <span>SHA-256:</span>
                  <code>{image.sha256.slice(0, 24)}…{image.sha256.slice(-12)}</code>
                </div>
              {/if}
            </div>
          {:else}
            <p class="usb-hint">
              Local files are checked for GPT and EFI structure only. Verify their source before writing.
            </p>
            {#if candidates.length > 0}
              <div class="usb-candidates">
                <span class="usb-cand-label">Found in Downloads:</span>
                {#each candidates as cand (cand.path)}
                  <button
                    type="button"
                    class="usb-cand-chip"
                    onclick={() => void loadImage(cand)}
                    disabled={busy}
                  >
                    <span>{cand.file_name}</span>
                    <span class="muted">{formatBytes(cand.size_bytes)}</span>
                  </button>
                {/each}
              </div>
            {/if}
          {/if}
        </section>

        <section class="usb-section">
          <div class="usb-section-head">
            <span class="usb-step">2</span>
            <h4>Target External USB Drive</h4>
            <button
              type="button"
              class="ghost small"
              onclick={() => void refreshDrives(false)}
              disabled={busy || loadingDrives}
            >
              {loadingDrives ? "Scanning…" : "Refresh"}
            </button>
          </div>

          {#if drives.length === 0}
            <div class="usb-empty">
              No eligible external USB drives detected. Plug in a USB stick and it will appear automatically.
            </div>
          {:else}
            <div class="usb-drive-list" role="radiogroup" aria-label="Target USB Drive">
              {#each drives as d (d.device)}
                <button
                  type="button"
                  class="usb-drive-card"
                  class:selected={selectedDevice === d.device}
                  onclick={() => handleSelectDrive(d.device)}
                  disabled={busy}
                  role="radio"
                  aria-checked={selectedDevice === d.device}
                >
                  <div class="usb-drive-main">
                    <span class="usb-radio" aria-hidden="true">
                      {selectedDevice === d.device ? "●" : "○"}
                    </span>
                    <div>
                      <div class="usb-drive-name">{d.name}</div>
                      <div class="usb-drive-meta">
                        <code>{d.device}</code> · {d.protocol}
                      </div>
                    </div>
                  </div>
                  <span class="usb-drive-size">{formatBytes(d.size_bytes)}</span>
                </button>
              {/each}
            </div>
          {/if}

          <div class="usb-options">
            <label class="usb-check-row">
              <input
                type="checkbox"
                bind:checked={ejectAfter}
                disabled={busy}
              />
              <span>Safely eject drive after SHA-256 verification</span>
            </label>
            <label class="usb-check-row">
              <input
                type="checkbox"
                bind:checked={allowLarge}
                onchange={() => void refreshDrives(false)}
                disabled={busy}
              />
              <span>Show drives larger than 2 TiB</span>
            </label>
          </div>
        </section>

        {#if selectedDrive}
          <section class="usb-section usb-confirm-box">
            <div class="usb-warn-head">
              <strong>All data on {selectedDrive.name} ({selectedDrive.device}, {formatBytes(selectedDrive.size_bytes)}) will be permanently erased.</strong>
            </div>
            {#if driveTooSmall && image}
              <p class="usb-error-inline">
                This drive ({formatBytes(selectedDrive.size_bytes)}) is smaller than the selected image ({formatBytes(image.size_bytes)}).
              </p>
            {:else}
              <label class="usb-confirm-label" for="usb-confirm-input">
                Type <code>{selectedDrive.short_id}</code> to unlock Erase &amp; Write:
              </label>
              <input
                id="usb-confirm-input"
                class="usb-confirm-input"
                type="text"
                bind:value={confirmInput}
                placeholder={selectedDrive.short_id}
                autocomplete="off"
                spellcheck="false"
                disabled={busy}
              />
            {/if}
          </section>
        {/if}

        {#if writing}
          {@render progressBar()}
        {/if}

        {#if errorMsg}
          <div class="usb-error-banner" role="alert">{errorMsg}</div>
        {/if}
      {/if}
    </div>

    {#if !writeResult}
      <footer class="usb-footer">
        <span class="usb-footer-note">
          Uses one-shot OS administrator permission + full SHA-256 readback check.
        </span>
        <div class="usb-footer-actions">
          <button
            type="button"
            class="ghost"
            onclick={onClose}
            disabled={busy}
          >
            Cancel
          </button>
          <button
            type="button"
            class="danger-btn"
            onclick={() => void handleFlash()}
            disabled={!canFlash}
          >
            {writing ? "Writing & Verifying…" : "Erase & Write USB"}
          </button>
        </div>
      </footer>
    {/if}
  </div>
</div>

<style>
  .usb-backdrop {
    position: fixed;
    inset: 0;
    z-index: 65;
    background: rgba(0, 0, 0, 0.48);
    backdrop-filter: blur(4px);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 20px;
  }

  .usb-sheet {
    width: min(620px, 100%);
    max-height: min(88vh, 720px);
    display: flex;
    flex-direction: column;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: 16px;
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.38);
    overflow: hidden;
  }

  .usb-header {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 16px;
    padding: 18px 20px 14px 22px;
    border-bottom: 1px solid var(--border);
  }

  .usb-header h3 {
    margin: 0;
    font-size: 17px;
    line-height: 1.3;
  }

  .usb-sub {
    margin: 4px 0 0;
    font-size: 12.5px;
    color: var(--text-muted);
    line-height: 1.45;
  }

  .usb-close {
    background: transparent;
    border: 1px solid transparent;
    color: var(--text-muted);
    width: 28px;
    height: 28px;
    border-radius: 8px;
    cursor: pointer;
    font-size: 13px;
    flex-shrink: 0;
  }

  .usb-close:hover:not(:disabled) {
    background: var(--surface-hover, rgba(127, 127, 127, 0.14));
    color: var(--text);
  }

  .usb-body {
    padding: 16px 22px;
    overflow-y: auto;
    display: flex;
    flex-direction: column;
    gap: 16px;
  }

  .usb-section {
    display: flex;
    flex-direction: column;
    gap: 10px;
  }

  .usb-section-head,
  .usb-image-row {
    flex-wrap: wrap;
  }

  .usb-section-head {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .usb-section-head h4 {
    margin: 0;
    font-size: 13.5px;
    font-weight: 600;
    flex: 1;
  }

  .usb-step {
    width: 20px;
    height: 20px;
    border-radius: 999px;
    background: var(--surface);
    border: 1px solid var(--border);
    font-size: 11px;
    font-weight: 600;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    color: var(--text-muted);
  }

  .usb-hint {
    margin: 0;
    font-size: 12.5px;
    color: var(--text-muted);
    line-height: 1.5;
  }

  .usb-image-card {
    padding: 12px 14px;
    border-radius: 10px;
    border: 1px solid var(--border);
    background: var(--surface);
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .usb-image-card.invalid {
    border-color: rgba(239, 68, 68, 0.5);
  }

  .usb-image-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
  }

  .usb-filename {
    font-size: 13px;
    word-break: break-all;
  }

  .usb-badge {
    font-size: 11px;
    font-weight: 600;
    padding: 2px 8px;
    border-radius: 999px;
    white-space: nowrap;
  }

  .usb-badge.ok {
    background: rgba(34, 197, 94, 0.14);
    color: #22c55e;
  }

  .usb-badge.err {
    background: rgba(239, 68, 68, 0.14);
    color: #ef4444;
  }

  .usb-meta,
  .usb-sha {
    font-size: 12px;
    color: var(--text-muted);
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    align-items: center;
  }

  .usb-candidates {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    align-items: center;
  }

  .usb-cand-label {
    font-size: 11.5px;
    color: var(--text-muted);
  }

  .usb-cand-chip {
    display: inline-flex;
    align-items: center;
    gap: 6px;
    padding: 5px 10px;
    font-size: 12px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--surface);
    color: var(--text);
    cursor: pointer;
  }

  .usb-cand-chip:hover:not(:disabled) {
    border-color: var(--accent, #e11d48);
  }

  .usb-cand-chip .muted {
    color: var(--text-muted);
    font-size: 11px;
  }

  .usb-empty {
    padding: 14px;
    border-radius: 10px;
    border: 1px dashed var(--border);
    font-size: 12.5px;
    color: var(--text-muted);
    text-align: center;
  }

  .usb-drive-list {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .usb-drive-card {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 10px 12px;
    border-radius: 10px;
    border: 1px solid var(--border);
    background: var(--surface);
    color: var(--text);
    cursor: pointer;
    text-align: left;
  }

  .usb-drive-card.selected {
    border-color: var(--accent, #e11d48);
    box-shadow: 0 0 0 1px var(--accent, #e11d48);
  }

  .usb-drive-main {
    display: flex;
    align-items: center;
    gap: 10px;
  }

  .usb-radio {
    font-size: 13px;
    color: var(--accent, #e11d48);
  }

  .usb-drive-name {
    font-size: 13px;
    font-weight: 600;
  }

  .usb-drive-meta {
    font-size: 11.5px;
    color: var(--text-muted);
    margin-top: 2px;
  }

  .usb-drive-size {
    font-size: 12.5px;
    font-weight: 600;
    color: var(--text-muted);
    white-space: nowrap;
  }

  .usb-options {
    display: flex;
    flex-wrap: wrap;
    gap: 14px;
    padding-top: 2px;
  }

  .usb-check-row {
    display: inline-flex;
    align-items: center;
    gap: 7px;
    font-size: 12px;
    color: var(--text-muted);
    cursor: pointer;
  }

  .usb-confirm-box {
    padding: 12px 14px;
    border-radius: 10px;
    border: 1px solid rgba(239, 68, 68, 0.45);
    background: rgba(239, 68, 68, 0.06);
  }

  .usb-warn-head {
    font-size: 12.5px;
    color: var(--text);
    line-height: 1.4;
  }

  .usb-confirm-label {
    font-size: 12px;
    color: var(--text-muted);
  }

  .usb-confirm-input {
    width: 100%;
    padding: 8px 10px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    color: var(--text);
    font-family: ui-monospace, SFMono-Regular, Menlo, monospace;
    font-size: 13px;
    box-sizing: border-box;
  }

  .usb-progress {
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .usb-progress-row {
    display: flex;
    justify-content: space-between;
    font-size: 12px;
    color: var(--text-muted);
  }

  .usb-progress-track {
    height: 6px;
    border-radius: 999px;
    background: var(--surface);
    overflow: hidden;
  }

  .usb-progress-fill {
    height: 100%;
    background: var(--accent, #e11d48);
    transition: width 220ms ease;
  }

  .usb-error-banner,
  .usb-error-inline {
    padding: 10px 12px;
    border-radius: 8px;
    background: rgba(239, 68, 68, 0.12);
    border: 1px solid rgba(239, 68, 68, 0.35);
    color: #f87171;
    font-size: 12.5px;
    margin: 0;
    line-height: 1.45;
  }

  .usb-success-card {
    display: flex;
    flex-direction: column;
    gap: 12px;
  }

  .usb-success-title {
    display: flex;
    align-items: center;
    gap: 8px;
    font-size: 15px;
    font-weight: 600;
    color: #22c55e;
  }

  .usb-check {
    width: 22px;
    height: 22px;
    border-radius: 999px;
    background: rgba(34, 197, 94, 0.16);
    display: inline-flex;
    align-items: center;
    justify-content: center;
    font-size: 13px;
  }

  .usb-success-sub {
    margin: 0;
    font-size: 13px;
    color: var(--text);
    line-height: 1.5;
  }

  .usb-hash-box {
    padding: 10px 12px;
    border-radius: 8px;
    background: var(--surface);
    border: 1px solid var(--border);
    display: flex;
    flex-direction: column;
    gap: 4px;
    font-size: 11.5px;
  }

  .usb-hash-label {
    color: var(--text-muted);
    font-weight: 600;
  }

  .usb-hash-box code {
    word-break: break-all;
    font-size: 11.5px;
  }

  .usb-next-steps {
    margin: 0;
    padding-left: 18px;
    font-size: 12.5px;
    color: var(--text-muted);
    line-height: 1.55;
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .usb-success-actions {
    display: flex;
    justify-content: flex-end;
    gap: 8px;
    margin-top: 4px;
  }

  .usb-footer {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 14px 22px;
    border-top: 1px solid var(--border);
    background: var(--surface);
  }

  .usb-footer-note {
    font-size: 11.5px;
    color: var(--text-muted);
  }

  .usb-footer-actions {
    display: flex;
    gap: 8px;
    flex-shrink: 0;
  }

  .danger-btn {
    padding: 8px 14px;
    border-radius: 8px;
    border: none;
    background: #dc2626;
    color: #fff;
    font-size: 13px;
    font-weight: 600;
    cursor: pointer;
  }

  .danger-btn:hover:not(:disabled) {
    background: #b91c1c;
  }

  .danger-btn:disabled {
    opacity: 0.45;
    cursor: not-allowed;
  }
</style>
