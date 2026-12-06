<script lang="ts">
  import { invoke } from "@tauri-apps/api/core";
  import { lumenApi, type LumenProfile, type LumenStatus } from "./lumenClient";

  let { status, onStatus, disabled = false }:
    { status: LumenStatus; onStatus: (status: LumenStatus) => void; disabled?: boolean } = $props();
  let alias = $state("");
  let profile = $state<LumenProfile>("flux3-klein");
  let loading = $state(false);
  let error = $state("");
  async function setBudget(value: string) {
    loading = true; error = "";
    try { onStatus(await lumenApi.setBudget(Number(value))); }
    catch (e) { error = String(e); }
    finally { loading = false; }
  }
  async function removeModel(alias: string) {
    loading = true; error = "";
    try { onStatus(await lumenApi.removeModel(alias)); }
    catch (e) { error = String(e); }
    finally { loading = false; }
  }
  async function shareImages(enabled: boolean) {
    loading = true; error = "";
    try { onStatus(await lumenApi.shareImages(enabled)); }
    catch (e) { error = String(e); }
    finally { loading = false; }
  }
  async function installRuntime() {
    loading = true; error = "";
    try { onStatus(await lumenApi.installRuntime()); }
    catch (e) { error = String(e); }
    finally { loading = false; }
  }
  async function importModel() {
    loading = true; error = "";
    try {
      // The native command selects each file; the WebView never supplies paths.
      onStatus(await invoke<LumenStatus>("lumen_import_model", { model: { alias, profile } }));
      alias = "";
    } catch (e) { error = String(e); }
    finally { loading = false; }
  }
</script>

<div class="lumen-config">
  <p>The LUCID engine manages model execution and placement. Model components are selected in native file dialogs and pinned before execution.</p>
  <label>Local per-device VRAM budget
    <select value={status.max_vram_gib} disabled={loading || disabled} onchange={(event) => void setBudget(event.currentTarget.value)}>
      {#each Array.from(new Set([4, 8, 12, 16, 24, 32, 48, 64, 96, 128, 256, status.max_vram_gib])).sort((a,b) => a-b) as budget}
        <option value={budget}>{budget} GiB</option>
      {/each}
    </select>
  </label>
  <p>Choose headroom suitable for your hardware. Larger models may need 24 GiB or more; The LUCID engine reserves the GPU through the shared workload scheduler.</p>
  <details open={!status.configured}>
    <summary>{status.managed_runtime ? "Managed image runtime configured" : status.configured ? "Operator-pinned developer runtime configured" : "Trusted image runtime required"}</summary>
    <p>The managed runtime is downloaded from the pinned stable-diffusion.cpp release, verifies all installed files, and supports local generation only. Distributed generation requires separately qualified operator-provisioned components.</p>
    {#if status.managed_runtime_available}
      <button type="button" disabled={loading || disabled} onclick={installRuntime}>
        {loading ? "Working…" : status.managed_runtime ? "Verify or repair managed runtime" : "Install managed runtime"}
      </button>
    {:else}
      <p>{status.managed_runtime_unavailable_reason ?? "No pinned managed distribution is available for this platform."}</p>
    {/if}
  </details>
  <details>
    <summary>Share image-generation GPU capacity</summary>
    <p>Sharing images is separate from text inference, limited to enrolled Trusted Circle peers and requires Cluster mode. {status.helper_configured ? "Operator-pinned helper configured." : "A manually provisioned, trusted helper is required; executable changes are disabled here."}</p>
    <div class="fields">
      <label><input type="checkbox" checked={status.share_images ?? false} disabled={loading || disabled || !status.helper_configured} onchange={(e) => void shareImages(e.currentTarget.checked)} /> Share image capacity</label>
    </div>
    {#if !status.cluster_enabled}<p>Cluster mode must be enabled in LUCID Settings before remote jobs will be accepted.</p>{/if}
  </details>
  <details open={status.models.length === 0}>
    <summary>Import your own image model</summary>
    <div class="fields">
      <label>Model alias <input bind:value={alias} placeholder="my-flux-model" maxlength="80" disabled={loading || disabled} /></label>
      <label>Model profile
        <select bind:value={profile} disabled={loading || disabled}>
          <option value="flux3-klein">FLUX.3 Klein</option>
          <option value="qwen-image-2.1-turbo">Qwen Image 2.1 Turbo</option>
          <option value="sd15">Stable Diffusion 1.5 (full checkpoint)</option>
        </select>
      </label>
      <p>{profile === "sd15" ? "Choose one full SafeTensors checkpoint." : "Choose SafeTensors denoiser, text encoder and VAE files in sequence."}</p>
      <button type="button" disabled={loading || disabled || !alias.trim()} onclick={importModel}>
        {loading ? "Selecting and verifying files…" : "Choose files and import model"}
      </button>
    </div>
  </details>
  {#if status.models.length}
    <details>
      <summary>Imported image models ({status.models.length})</summary>
      {#each status.models as model (model.alias)}
        <div class="fields"><span>{model.alias} · {model.profile}</span>
          <button type="button" disabled={loading || disabled} onclick={() => removeModel(model.alias)}>Remove from catalog</button>
        </div>
      {/each}
      <p>Removing an entry does not delete any model files.</p>
    </details>
  {/if}
  {#if error}<p role="alert">{error}</p>{/if}
</div>

<style>
  .lumen-config { padding: .65rem; font-size: .78rem; }
  details { margin-top: .55rem; }
  summary { cursor: pointer; font-weight: 600; }
  .fields { display: flex; flex-wrap: wrap; gap: .5rem; margin: .5rem 0; align-items: center; }
  label { display: flex; flex-direction: column; gap: .25rem; }
  button, select, input { color: inherit; background: transparent; border: 1px solid currentColor; border-radius: 7px; padding: .35rem .55rem; font: inherit; }
  button:disabled { opacity: .5; }
</style>
