import { invoke } from "@tauri-apps/api/core";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { newUuid } from "./chatClient";

export type LumenProfile = "sd15" | "flux3-klein" | "qwen-image-2.1-turbo";
export interface LumenCatalogItem {
  id: string;
  name: string;
  description: string;
  profile: LumenProfile;
  total_bytes: number;
  file_count: number;
  recommended_vram_gib: number;
  installed: boolean;
}
export interface LumenDownloadState {
  id: string;
  name: string;
  state: "downloading" | "error";
  phase: "runtime" | "weights" | "verifying";
  downloaded_bytes: number;
  total_bytes: number;
  file_index: number;
  file_count: number;
  current_file: string;
  error?: string | null;
}
export interface LumenStatus {
  configured: boolean;
  managed_runtime?: boolean;
  managed_runtime_available?: boolean;
  managed_runtime_unavailable_reason?: string | null;
  max_vram_gib: number;
  cluster_enabled: boolean;
  distributed_ready: boolean | null;
  distributed_profiles?: LumenProfile[];
  helper_configured?: boolean;
  share_images?: boolean;
  models: { alias: string; profile: LumenProfile }[];
  catalog?: LumenCatalogItem[];
  download?: LumenDownloadState | null;
}
export interface LumenResult {
  model: string; width: number; height: number; seed: number; cid: string;
  route?: "local" | "distributed"; block_counts?: number[] | null; plan_sha256?: string | null;
  duration_ms: number; data_url: string; prompt?: string;
}
export interface ImageRequest { model: string; prompt: string; width: number; height: number; seed: number; reference_data_url?: string; execution?: "auto" | "local" | "distributed" }
interface Progress { request_id: string; fraction?: number | null; message?: string | null }
const PNG_PREFIX = "data:image/png;base64,";
const MAX_PNG_CHARS = Math.ceil(16 * 1024 * 1024 / 3) * 4;
// The native bridge performs bounded PNG decoding and CID verification. This
// presentation check keeps non-image URLs from ever reaching an image element.
function requirePngDataUrl(value: unknown): string {
  if (typeof value !== "string" || !value.startsWith(PNG_PREFIX) ||
      value.length <= PNG_PREFIX.length || value.length > PNG_PREFIX.length + MAX_PNG_CHARS) {
    throw new Error("Invalid PNG data URL");
  }
  return value;
}
export const lumenApi = {
  status: () => invoke<LumenStatus>("lumen_status"),
  setBudget: (maxVramGib: number) => invoke<LumenStatus>("lumen_set_budget", { maxVramGib }),
  removeModel: (alias: string) => invoke<LumenStatus>("lumen_remove_model", { alias }),
  pickReference: async () => {
    const reference = await invoke<string | null>("lumen_pick_reference");
    return reference === null ? null : requirePngDataUrl(reference);
  },
  exportPng: (image: LumenResult) => invoke<boolean>("lumen_export_png", { cid: image.cid, dataUrl: image.data_url }),
  configureHelper: (runtime: string, device: string) => invoke<LumenStatus>("lumen_configure_helper", { runtime, device }),
  shareImages: (enabled: boolean) => invoke<LumenStatus>("lumen_share_images", { enabled }),
  installRuntime: () => invoke<LumenStatus>("lumen_configure_runtime", { confirmPermission: true }),
  importModel: (model: { profile: LumenProfile; alias?: string }) =>
    invoke<LumenStatus>("lumen_import_model", { model }),
  downloadModel: (id: string) => invoke<LumenStatus>("lumen_download_model", { id }),
  cancelDownload: () => invoke<LumenStatus>("lumen_cancel_download"),
};
export async function generateImage(request: ImageRequest, signal: AbortSignal, onProgress: (progress: Progress) => void): Promise<LumenResult> {
  if (request.reference_data_url !== undefined) requirePngDataUrl(request.reference_data_url);
  const requestId = newUuid();
  const cancel = () => { void invoke("lumen_cancel", { requestId }).catch(() => {}); };
  const unlisten = await getCurrentWebviewWindow().listen<Progress>("lucid://lumen-progress", ({ payload }) => {
    if (payload.request_id !== requestId) return;
    // If Stop raced the native reservation, the first worker event proves the
    // job now exists. Repeat cancellation instead of leaving a job running.
    if (signal.aborted) cancel();
    else onProgress(payload);
  });
  try {
    if (signal.aborted) throw new Error("Image generation cancelled");
    signal.addEventListener("abort", cancel, { once: true });
    const result = await invoke<LumenResult>("lumen_generate", { request: { ...request, request_id: requestId } });
    if (signal.aborted) throw new Error("Image generation cancelled");
    requirePngDataUrl(result.data_url);
    return result;
  } finally {
    signal.removeEventListener("abort", cancel);
    unlisten();
  }
}
