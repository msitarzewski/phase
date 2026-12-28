import { invoke } from "@tauri-apps/api/core";

export interface EnrollmentStatus {
  state: string;
  message: string;
}

export interface PolicySummary {
  manual_pause: boolean;
  auto_pause_on_battery: boolean;
  thermal_limit_c: number | null;
  max_concurrent_remote_jobs?: number;
}

export type ClusterSpreadMode = "local_first" | "spread";

export interface PoolHelperInfo {
  label: string;
  peer_id: string;
  usable_bytes: number;
  backend: string;
  hardware_summary?: string | null;
  path: string;
  state: string;
}

export interface ClusterPoolSummary {
  cluster_enabled: boolean;
  spread_mode: ClusterSpreadMode;
  pause_on_relayed: boolean;
  local_excluded?: boolean;
  local_usable_bytes: number;
  local_backend: string;
  total_pool_bytes: number;
  online_helpers: PoolHelperInfo[];
}

export interface PeerClusterMetadata {
  device_name?: string | null;
  hardware_summary?: string | null;
  backend?: string | null;
  usable_bytes: number;
  serving: boolean;
  status: "ready" | "warming" | "refused" | "update_required" | "stale" | string;
  refusal_reason?: string | null;
}

export interface DaemonStatus {
  running: boolean;
  state: string;
  peer_count: number;
  authorized_peer_count?: number;
  active_path: string;
  model_count: number;
  api_address: string;
  chat_app_url: string;
  llama_ctx_size: number;
  llama_kv_cache_q8?: boolean;
  /** Desktop Chat reply length limit (`num_predict`), already bounded by the context window. */
  chat_max_output_tokens?: number;
  /** Summarize earlier turns automatically when a chat nears its context window. */
  chat_auto_compact?: boolean;
  /** Allow Chat to offer the `generate_image` tool when an image backend is ready. */
  chat_image_tool_enabled?: boolean;
  /** Whether the Desktop Chat history sidebar is open. */
  chat_sidebar_open?: boolean;
  cluster_enabled?: boolean;
  cluster_helper_budget_bytes?: number | null;
  disk_budget_bytes?: number | null;
  model_storage_dir?: string | null;
  model_storage_is_custom?: boolean;
  device_name?: string | null;
  peer_labels?: Record<string, string>;
  cluster_auto_split?: boolean;
  cluster_spread_mode?: ClusterSpreadMode;
  cluster_pause_on_relayed?: boolean;
  cluster_exclude_local?: boolean;
  cluster_gpu_order?: string[];
  onboarding_completed: boolean;
  /** Opt-in ("Discover for me") extended read-only discovery of local engines & GGUF stores. */
  auto_discover_local_models?: boolean;
  providing_enabled: boolean;
  public_consume_enabled?: boolean;
  /** Other apps on this computer may choose Public Pool models (default off).
   *  Missing when the engine is older than this setting. */
  public_consume_apps_enabled?: boolean;
  public_donate_enabled?: boolean;
  /**
   * Offer this coordinator's pooled Trusted Circle model on the Public Pool
   * as one whole-model provider (default off; strangers never reach helpers).
   */
  public_donate_cluster_models?: boolean;
  /**
   * Operator approval for Bridged Local Studio capabilities their licence
   * marks shareable to reach the Public Pool (default off). Absent when the
   * daemon predates it; the setting is then never sent.
   */
  public_donate_bridged_capabilities?: boolean;
  public_pool_stats?: {
    providers_online: number;
    models_available: number;
    pooled_gpu_bytes: number;
    median_rtt_ms?: number | null;
    avg_tok_per_s?: number | null;
  } | null;
  providing_models: string[];
  /**
   * Models pinned to stay warm (lucidd `pinned_cluster_models`). Pins take
   * effect only while providing and cluster sharing are both on. Absent when
   * the daemon predates Keep Warm.
   */
  pinned_cluster_models?: string[];
  /**
   * Phase B4: Public Pool traffic runs on a per-session ephemeral libp2p
   * transport, isolated from this device's Trusted Circle PeerId. Absent
   * when the daemon predates it; only an explicit `true` is shown.
   */
  public_ephemeral_active?: boolean;
  tor_socks5_active?: boolean;
  tor_socks5_proxy?: string | null;
  paused_reason: string | null;
  enrollment: EnrollmentStatus | null;
  policy: PolicySummary;
}

export interface HardwareCapability {
  os: string;
  arch: string;
  cpu_cores: number;
  total_memory_bytes: number;
  available_memory_bytes: number;
  gpu_backend: string;
  gpu_name: string | null;
  gpu_vram_bytes: number | null;
  recommended_max_model_bytes: number;
  summary: string;
  device_name?: string;
  free_disk_bytes?: number;
  can_contribute?: boolean;
  contribute_reason?: string | null;
  recommended_memory_budget_bytes?: number;
  max_memory_budget_bytes?: number;
  recommended_disk_budget_bytes?: number;
  max_disk_budget_bytes?: number;
}

export interface DetectedInferenceEngine {
  id: string;
  name: string;
  running: boolean;
  store_found: boolean;
  binary_path?: string | null;
  model_count: number;
}

export interface ExistingInferenceStatus {
  ollama_running: boolean;
  ollama_version: string | null;
  ollama_store_found: boolean;
  lmstudio_store_found: boolean;
  lmstudio_running?: boolean;
  auto_discover_enabled?: boolean;
  detected_engines?: DetectedInferenceEngine[];
}

export function autoDiscoverActive(
  status?: Pick<DaemonStatus, "auto_discover_local_models"> | null,
  probe?: { existing_inference?: Pick<ExistingInferenceStatus, "auto_discover_enabled"> | null } | null,
): boolean {
  if (typeof status?.auto_discover_local_models === "boolean") {
    return status.auto_discover_local_models;
  }
  return Boolean(probe?.existing_inference?.auto_discover_enabled);
}

export function summarizeDetectedEngines(
  existing?: ExistingInferenceStatus | null,
): string | null {
  const engines = existing?.detected_engines ?? [];
  if (engines.length === 0) return null;
  return engines
    .map((engine) => {
      const details: string[] = [];
      if (engine.running) details.push("running");
      if (engine.model_count > 0) {
        details.push(
          engine.model_count === 1 ? "1 model" : `${engine.model_count} models`,
        );
      }
      return details.length > 0 ? `${engine.name} (${details.join(", ")})` : engine.name;
    })
    .join(" · ");
}

export interface RuntimeBinaryStatus {
  installed_tag?: string | null;
  latest_tag?: string;
  update_available?: boolean;
  status: "ready" | "detected_unpinned" | "not_installed" | "tampered" | string;
  pinned_path: string | null;
  pinned_sha256: string | null;
  detected_path: string | null;
  downloadable_tag: string | null;
  downloadable_backend: string | null;
  downloadable_size_bytes: number | null;
}

export function runtimeUpdateButton(
  runtime: Pick<RuntimeBinaryStatus, "installed_tag" | "latest_tag" | "update_available">,
  torActive: boolean,
  busy: boolean,
) {
  if (!runtime.update_available) return null;
  const { installed_tag, latest_tag } = runtime;
  return {
    label: installed_tag && latest_tag
      ? `Update Runtime (${installed_tag} → ${latest_tag})`
      : "Update Runtime",
    disabled: torActive || busy,
  };
}

export interface DiscoveredLocalModel {
  name: string;
  path: string;
  size_bytes: number;
  source: string;
  quantization: string | null;
  fits_hardware: boolean;
  supports_vision?: boolean;
  mmproj_path?: string | null;
}

export interface SystemProbe {
  hardware: HardwareCapability;
  existing_inference: ExistingInferenceStatus;
  runtime: RuntimeBinaryStatus;
  discovered_models: DiscoveredLocalModel[];
  onboarding_completed: boolean;
  providing_enabled: boolean;
}

export interface ModelEntry {
  id: string;
  name: string;
  cid: string | null;
  source: string;
  public_pool?: boolean;
  size_bytes: number;
  quantization: string | null;
  peer_count: number;
  on_device: boolean;
  available_locally: boolean;
  providing: boolean;
  /** Pinned to stay warm across idle timeouts (absent on older daemons). */
  pinned?: boolean;
  can_request: boolean;
  supports_vision?: boolean;
  modalities?: string[];
  needs_restart?: boolean;
  fits_hardware: boolean;
  fits_local?: boolean;
  fits_pool?: boolean;
  pool_mode?: "local" | "sharded" | "needs_memory";
  required_slices?: number | null;
  online_slices?: number | null;
  shortfall_bytes?: number;
  local_path: string | null;
}

/** Most models lucidd keeps warm at once (`MAX_PINNED_CLUSTER_MODELS`). */
export const MAX_PINNED_CLUSTER_MODELS = 8;

/** Reply of `POST /api/lucid/cluster/pin`. */
export interface ClusterPinResponse {
  model: string;
  pinned: boolean;
  changed: boolean;
  pinned_cluster_models: string[];
  /** Pins are in effect: providing and cluster sharing are on. */
  keep_warm_active: boolean;
}

/** How the Models sheet shows one model's Keep Warm switch. */
export interface KeepWarmControl {
  /** Shown for models this device provides while cluster sharing is on. */
  visible: boolean;
  pinned: boolean;
  /** Turning it on is refused: the pin limit is reached. */
  atLimit: boolean;
  help: string;
}

/** lucidd's pin identity: case-insensitive, `name` and `name:latest` alike. */
function keepWarmKey(name: string): string {
  return name.trim().toLowerCase().replace(/:latest$/, "");
}

/** Whether `model` is pinned, by its daemon flag or the status pin list. */
export function isModelPinned(
  model: Pick<ModelEntry, "name" | "cid" | "pinned">,
  pins?: readonly string[] | null,
): boolean {
  if (typeof model.pinned === "boolean") return model.pinned;
  const keys = new Set((pins ?? []).map(keepWarmKey));
  return keys.has(keepWarmKey(model.name)) || (!!model.cid && keys.has(keepWarmKey(model.cid)));
}

/**
 * Keep Warm for one model. Only models stored on and provided by this device
 * can be kept warm, and only while cluster sharing is on (never under Tor,
 * never for Trusted Circle or Public Pool entries served elsewhere).
 */
export function keepWarmControl(
  model: Pick<
    ModelEntry,
    "name" | "cid" | "pinned" | "on_device" | "providing" | "source" | "public_pool"
  >,
  status:
    | Pick<
        DaemonStatus,
        | "cluster_enabled"
        | "tor_socks5_active"
        | "pinned_cluster_models"
        | "public_donate_enabled"
        | "public_donate_cluster_models"
        | "paused_reason"
      >
    | null
    | undefined,
): KeepWarmControl {
  const pins = status?.pinned_cluster_models ?? [];
  const pinned = isModelPinned(model, pins);
  const visible =
    !!status?.cluster_enabled &&
    !status.tor_socks5_active &&
    model.on_device &&
    model.providing &&
    model.source !== "network" &&
    !model.public_pool;
  const atLimit = !pinned && pins.length >= MAX_PINNED_CLUSTER_MODELS;
  const publicPool = !!status?.public_donate_enabled && !!status?.public_donate_cluster_models;
  let help: string;
  if (atLimit) {
    help = `Up to ${MAX_PINNED_CLUSTER_MODELS} models can be kept warm. Turn Keep Warm off for another model first.`;
  } else if (pinned && status?.paused_reason) {
    help = "Stays loaded while sharing is paused, and re-warms once sharing resumes.";
  } else if (pinned) {
    help = publicPool
      ? "Stays loaded across idle timeouts and re-warms after restarts, so your Trusted Circle and the Public Pool can always use it."
      : "Stays loaded across idle timeouts and re-warms after restarts, so your Trusted Circle can always use it.";
  } else {
    help =
      "Keep this model loaded across idle timeouts and re-warm it after restarts. It holds memory on this device and its cluster helpers while on.";
  }
  return { visible, pinned, atLimit, help };
}

export interface PeerEntry {
  peer_id: string;
  path?: string | null;
  authorized?: boolean;
  enrollment_direction?: "mutual" | "outbound_only" | "inbound_only" | "none" | string;
}

/** A device that completed enrollment through one of this device's invites. */
export interface RecentJoinEvent {
  /** Non-secret hex invitation ID; absent on pre-v0.3.3 daemons. */
  invitation_id?: string;
  peer_id: string;
  mutual: boolean;
  joined_at: number;
}

export interface OverviewPayload {
  status: DaemonStatus;
  probe: SystemProbe | null;
  models: ModelEntry[];
  model_dirs: string[];
  pool?: ClusterPoolSummary | null;
  peers: PeerEntry[] | null;
  enrolled_peers?: string[] | null;
  /** Absent when the daemon predates join tracking. */
  recent_joins?: RecentJoinEvent[];
}

export interface ProvideResponse {
  providing_enabled: boolean;
  approved_provide_models: string[];
  runtime_ready: boolean;
  restart_required: boolean;
  purged_cid?: string | null;
  purged_bytes?: number;
}

/** One pinned, SHA-256-verified starter text + vision model (lucidd catalog). */
export interface StarterModelItem {
  id: string;
  name: string;
  description: string;
  recommended_ram_gib: number;
  supports_vision: boolean;
  total_bytes: number;
  file_count: number;
  /** Every pinned file is on disk at its exact size. */
  installed: boolean;
  /** Loaded in the local catalog and selectable in Chat. */
  registered: boolean;
  /** What this model needs next. */
  setup: StarterSetupState;
  fits_local: boolean;
  fits_cluster: boolean;
  fits_disk: boolean;
}

/**
 * - `download`: not on disk yet.
 * - `needs_register`: verified files without a saved registration; Finish
 *   Setup re-verifies locally (no network) and adds it.
 * - `restart`: saved; loads once the engine restarts with llama.cpp.
 * - `loading`: saved; the engine is still verifying it after a start.
 * - `ready`: listed in Chat.
 */
export type StarterSetupState = "download" | "needs_register" | "restart" | "loading" | "ready";

export interface StarterDownloadState {
  id: string;
  name: string;
  state: "downloading" | "error";
  phase: "downloading" | "verifying" | "registering" | "cancelling";
  downloaded_bytes: number;
  total_bytes: number;
  file_index: number;
  file_count: number;
  current_file: string;
  error: string | null;
}

export interface StarterModelsStatus {
  models: StarterModelItem[];
  recommended_id: string;
  download: StarterDownloadState | null;
  local_worker_active: boolean;
  /** Some installed starter has `setup: "restart"`. */
  restart_required: boolean;
}

export interface InviteResponse {
  /** Non-secret hex invitation ID for correlating join confirmations. */
  invitation_id?: string;
  /** Raw `lucid://join/…` deep link. */
  invitation: string;
  /**
   * `https://phasebased.net/join#…`: opens from iMessage, Slack or WhatsApp.
   * The invite stays in the `#` fragment, which browsers never send to the site.
   */
  universal_url?: string;
  mutual?: boolean;
  /** Unix seconds. */
  expires_at: number;
  grant_expires_at: number;
}

/** A read-only preview of a pasted invite; joining is a separate step. */
export interface InviteInspection {
  valid: boolean;
  error?: string | null;
  /** The inviter asks the joiner to share back (Mutual Circle). */
  mutual: boolean;
  /** Unix seconds. */
  expires_at?: number | null;
  issuer_fingerprint?: string | null;
  issuer_peer_id?: string | null;
}

/**
 * Phase 2 pairing: a LUCID device seen on this Wi-Fi (mDNS). Peers paired
 * both ways report `enrollment_direction: "mutual"`.
 */
export interface NearbyPeer {
  peer_id: string;
  /** Short, non-secret device ID, e.g. "A1B2-C3D4". */
  fingerprint: string;
  /** e.g. "Michael's MacBook · A1B2-C3D4" or "LUCID · A1B2-C3D4". */
  label: string;
  addresses: string[];
  already_enrolled: boolean;
  /** `outbound`: this device uses theirs. `inbound`: they use this device. */
  enrollment_direction: "none" | "outbound" | "inbound" | "mutual";
}

export interface NearbyPeersResponse {
  available: boolean;
  /** Why nearby pairing is off: "tor_mode" | "outbound_only" | null. */
  reason?: string | null;
  /** Unix seconds this device stays discoverable until; null when it isn't. */
  discoverable_until?: number | null;
  /** This device's own Nearby label (e.g. "LUCID · A1B2-C3D4"). */
  local_label?: string | null;
  peers: NearbyPeer[];
}

export type PairSessionState =
  | "waiting_peer"
  | "awaiting_confirm"
  | "waiting_remote_confirm"
  | "completed"
  | "failed"
  | "cancelled"
  | "burned"
  | "expired";

/**
 * One Phase 2 pairing attempt. `sas`: Nearby on Wi-Fi, confirmed by matching
 * 6-digit codes on both screens. `pake`: a short spoken code (CPace).
 */
export interface PairSessionInfo {
  session_id: string;
  mode: "sas" | "pake";
  role: "initiator" | "responder";
  state: PairSessionState;
  peer_id?: string | null;
  peer_fingerprint?: string | null;
  peer_label?: string | null;
  /** 6 digits, e.g. "482917". */
  sas_code?: string | null;
  /** Spoken code, e.g. "742-coral-pine". */
  code?: string | null;
  mutual_requested: boolean;
  mutual_granted?: boolean | null;
  /** Wrong-code tries left on the inviter's spoken code; starts at 3. */
  attempts_remaining?: number | null;
  /** Unix seconds. */
  expires_at: number;
  message?: string | null;
}

export interface PendingPairsResponse {
  sessions: PairSessionInfo[];
}

export interface ClusterNodeInfo {
  device_name?: string | null;
  available_memory_bytes?: number | null;
  backend?: string | null;
  summary?: string | null;
}

export interface ClusterQuorumHelper {
  label: string;
  slices: number;
  backend: string | null;
  status: "online" | "stale" | "refused" | "in_use" | "update_required" | string;
  usable_bytes?: number;
  hardware_summary?: string | null;
}

export interface ClusterQuorumModel {
  model: string;
  model_cid: string;
  ctx_size: number;
  required_slices: number;
  online_slices: number;
  state: "waiting" | "ready" | "loading" | "blocked" | string;
  reason: string | null;
  slice_bytes: number;
  local_slices: number;
  helpers: ClusterQuorumHelper[];
}

export interface ClusterStatus {
  cluster_enabled?: boolean | null;
  cluster_rpc_peers?: string[] | null;
  cluster_tensor_split?: string | null;
  cluster_helper_budget_bytes?: number | null;
  disk_budget_bytes?: number | null;
  peer_labels?: Record<string, string>;
  peer_metadata?: Record<string, PeerClusterMetadata>;
  cluster_auto_split?: boolean;
  cluster_spread_mode?: ClusterSpreadMode;
  cluster_pause_on_relayed?: boolean;
  cluster_exclude_local?: boolean;
  cluster_gpu_order?: string[];
  quorum?: ClusterQuorumModel[];
  active_rpc_offload?: boolean | null;
  trust_label?: string | null;
  local_node?: ClusterNodeInfo | null;
  connected_peers?: PeerEntry[] | null;
  enrolled_peers?: string[] | null;
}

export interface PopoverStatePayload {
  status: DaemonStatus;
  probe: SystemProbe | null;
  cluster: ClusterStatus | null;
  launch_at_login: boolean;
}

export type TrustLabel =
  | "local"
  | "remote-pending"
  | "remote-receipt-verified"
  | "remote-spot-checked"
  | "trusted-circle-sharded";

export interface ClusterStatusResponse {
  status: ClusterStatus;
  response_trust_label: TrustLabel | null;
  quorum?: ClusterQuorumModel[];
  cluster_helper_budget_bytes?: number | null;
  cluster_auto_split?: boolean;
  cluster_spread_mode?: ClusterSpreadMode;
  cluster_pause_on_relayed?: boolean;
  cluster_exclude_local?: boolean;
  cluster_gpu_order?: string[];
}

export interface TelemetryQuorum {
  required: number;
  online: number;
  state: string;
}

export interface TelemetryRequest {
  id: number;
  endpoint: string;
  model: string;
  phase: "queued" | "routing" | "loading" | "streaming" | "done" | "error" | string;
  route: string | null;
  trust_label: string | null;
  started_at_ms: number;
  elapsed_ms: number;
  ttft_ms: number | null;
  total_ms: number | null;
  tokens: number;
  tok_per_s: number;
  done_reason: string | null;
  /** Present on daemons with a model-slot queue; null when not queued. */
  queue_position?: number | null;
  queue_depth?: number | null;
  local_slices?: number | null;
  quorum?: TelemetryQuorum | null;
}

export interface TelemetryHelperHydration {
  state: "hydrating" | "ready" | "partial" | "error" | string;
  ready_tensors: number;
  total_tensors: number;
  ready_bytes: number;
  total_bytes: number;
  bytes_per_sec: number;
  error?: string | null;
}

export interface TelemetryHelper {
  label: string;
  slice_pct: number | null;
  slices?: number | null;
  backend?: string | null;
  layers?: number | null;
  path: string;
  rtt_ms?: number | null;
  active_tunnels: number;
  tx_bytes: number;
  rx_bytes: number;
  dedup_hits?: number;
  dedup_saved_bytes?: number;
  hydration?: TelemetryHelperHydration | null;
}

export interface TelemetryCirclePeer {
  label: string;
  path: string;
  online: boolean;
}

export interface TelemetryPayload {
  timestamp_ms: number;
  image_activity?: { role: "coordinator" | "helper"; route: "local" | "distributed"; phase: string; fraction: number | null; block_counts: number[] } | null;
  active_requests: TelemetryRequest[];
  recent_requests: TelemetryRequest[];
  cluster: {
    cluster_enabled: boolean;
    local_excluded?: boolean;
    active_rpc_offload: boolean;
    tensor_split: string | null;
    local_backend: string;
    local_slice_pct: number | null;
    local_slices?: number | null;
    local_layers?: number | null;
    total_layers?: number | null;
    quorum?: TelemetryQuorum | null;
    resident_models: string[];
    helpers: TelemetryHelper[];
    circle_peers?: TelemetryCirclePeer[];
  };
  local_slices?: number | null;
  quorum?: TelemetryQuorum | null;
  /** Model-slot queue counters; null/absent when the daemon has no slot queue. */
  queue?: {
    active_slots: number;
    max_slots: number;
    queued: number;
    max_queue_depth: number;
  } | null;
}

export type ThemePreference = "system" | "light" | "dark";

export function applyDocumentTheme(theme: ThemePreference): void {
  if (typeof document === "undefined") return;
  const root = document.documentElement;
  if (theme === "light" || theme === "dark") {
    root.dataset.theme = theme;
  } else {
    delete root.dataset.theme;
  }
}

/** Chat apps wrap or pad long links when pasted; an invite never contains whitespace. */
export function normalizeInviteInput(raw: string): string {
  return raw.replace(/\s+/g, "");
}

/** The link to send: the https universal link when the daemon minted one. */
export function inviteShareLink(invite: Pick<InviteResponse, "invitation" | "universal_url">): string {
  const universal = invite.universal_url?.trim();
  return universal ? universal : invite.invitation;
}

export function recentJoinKey(join: RecentJoinEvent): string {
  return join.invitation_id ? `${join.invitation_id}:${join.peer_id}` : `${join.peer_id}@${join.joined_at}`;
}

/**
 * Find the join confirmation for `activeInvite`.
 *
 * When the daemon provides `invitation_id`, matches strictly by `invitation_id`
 * so an unrelated earlier invite redeemed in the background never flips this
 * modal to "Connected". Falls back to the baseline recency diff only for older
 * daemons that omit `invitation_id`.
 */
export function matchInviteJoin(
  activeInvite: Pick<InviteResponse, "invitation_id"> | null | undefined,
  baselineKeys: readonly string[] | null | undefined,
  joins: readonly RecentJoinEvent[] | null | undefined,
): RecentJoinEvent | null {
  if (!activeInvite || !joins || joins.length === 0) return null;
  const targetId = activeInvite.invitation_id?.trim();
  if (targetId) {
    return joins.find((join) => join.invitation_id === targetId) ?? null;
  }
  if (!baselineKeys) return null;
  const fresh = newRecentJoins(new Set(baselineKeys), joins);
  return fresh.at(-1) ?? null;
}

/** Joins whose key is not in `seen`, oldest first. */
export function newRecentJoins(
  seen: ReadonlySet<string>,
  joins: readonly RecentJoinEvent[] | null | undefined,
): RecentJoinEvent[] {
  if (!joins) return [];
  return joins
    .filter((join) => !seen.has(recentJoinKey(join)))
    .sort((a, b) => a.joined_at - b.joined_at);
}

/** "Expires in 28 min" for a unix-seconds deadline; rounds down so it never overstates. */
export function inviteExpiryLabel(
  expiresAtSeconds: number | null | undefined,
  nowMs: number,
): string | null {
  if (typeof expiresAtSeconds !== "number" || !Number.isFinite(expiresAtSeconds)) return null;
  const remaining = Math.floor(expiresAtSeconds - nowMs / 1000);
  if (remaining <= 0) return "Expired";
  if (remaining < 60) return `Expires in ${remaining} s`;
  if (remaining < 2 * 3600) return `Expires in ${Math.floor(remaining / 60)} min`;
  return `Expires in ${Math.floor(remaining / 3600)} h`;
}

export type JoinInputKind = "spoken_code" | "invite_link" | "unknown";

/** "742-coral-pine", "742 coral pine", " 742_CORAL_PINE ": 3 digits and 2 words. */
const SPOKEN_CODE_PATTERN = /^(\d{3})[\s_-]+([a-z]+)[\s_-]+([a-z]+)$/i;
/** Link forms lucidd's parser accepts; matched case-insensitively so lucidd reports any casing problem. */
const INVITE_LINK_PREFIXES = [
  "lucid://join/",
  "https://phasebased.net/join#",
  "https://phasebased.net/join/#",
  "https://phasebased.net/join.html#",
] as const;
/** A bare invite token is a base64url signed document: hundreds of characters, far longer than any spoken code. */
const BARE_INVITE_TOKEN_PATTERN = /^[A-Za-z0-9_-]{64,}$/;

/** What the Join box holds: a spoken pairing code, an invite link, or neither yet. */
export function detectJoinInputKind(raw: string): JoinInputKind {
  if (SPOKEN_CODE_PATTERN.test(raw.trim())) return "spoken_code";
  const compact = normalizeInviteInput(raw);
  if (!compact) return "unknown";
  const lower = compact.toLowerCase();
  if (INVITE_LINK_PREFIXES.some((prefix) => lower.startsWith(prefix) && lower.length > prefix.length)) {
    return "invite_link";
  }
  // lucidd also accepts the raw signed JSON document.
  if (compact.startsWith("{")) return "invite_link";
  if (BARE_INVITE_TOKEN_PATTERN.test(compact)) return "invite_link";
  return "unknown";
}

/**
 * The invite exactly as lucidd parses it: whitespace removed, and a bare token
 * wrapped as `lucid://join/<token>` (lucidd accepts only the link forms).
 */
export function inviteLinkForDaemon(raw: string): string {
  const compact = normalizeInviteInput(raw);
  return BARE_INVITE_TOKEN_PATTERN.test(compact) ? `lucid://join/${compact}` : compact;
}

/** Lowercase `NNN-word-word`, whatever separators or casing were typed. */
export function normalizeSpokenCode(raw: string): string {
  return raw
    .trim()
    .toLowerCase()
    .split(/[\s_-]+/)
    .filter(Boolean)
    .join("-");
}

/** "482917" → "482 917": two groups of three read faster than six digits. */
export function formatSasCode(raw: string | null | undefined): string {
  const digits = (raw ?? "").replace(/\D/g, "");
  if (digits.length === 6) return `${digits.slice(0, 3)} ${digits.slice(3)}`;
  return (raw ?? "").trim();
}

/** "4:59" until a unix-seconds deadline; "0:00" once passed; null when unknown. */
export function pairCountdownLabel(expiresAtSeconds: number | null | undefined, nowMs: number): string | null {
  if (typeof expiresAtSeconds !== "number" || !Number.isFinite(expiresAtSeconds)) return null;
  const remaining = Math.max(0, Math.floor(expiresAtSeconds - nowMs / 1000));
  const minutes = Math.floor(remaining / 60);
  const seconds = remaining % 60;
  return `${minutes}:${String(seconds).padStart(2, "0")}`;
}

/** "3 tries left"; null when the daemon doesn't count tries. */
export function pairAttemptsLabel(attempts: number | null | undefined): string | null {
  if (typeof attempts !== "number" || !Number.isFinite(attempts)) return null;
  if (attempts <= 0) return "No tries left";
  return attempts === 1 ? "1 try left" : `${attempts} tries left`;
}

const NEARBY_DIRECTION_RANK: Record<NearbyPeer["enrollment_direction"], number> = {
  none: 0,
  inbound: 1,
  outbound: 1,
  mutual: 2,
};

/**
 * Nearby devices worth a Pair button: everything not already paired both
 * ways, unpaired devices first, then one-way ones, each by label.
 */
export function visibleNearbyPeers(peers: readonly NearbyPeer[] | null | undefined): NearbyPeer[] {
  return (peers ?? [])
    .filter((peer) => peer.enrollment_direction !== "mutual")
    .sort(
      (a, b) =>
        (NEARBY_DIRECTION_RANK[a.enrollment_direction] ?? 1) - (NEARBY_DIRECTION_RANK[b.enrollment_direction] ?? 1) ||
        a.label.localeCompare(b.label) ||
        a.peer_id.localeCompare(b.peer_id),
    );
}

/**
 * The device name in a nearby label: "Michael's MacBook · A1B2-C3D4" →
 * "Michael's MacBook", since the fingerprint is shown on its own.
 */
export function nearbyDeviceName(label: string | null | undefined, fingerprint: string | null | undefined): string {
  const text = (label ?? "").trim();
  const fp = (fingerprint ?? "").trim();
  if (fp) {
    const suffix = ` · ${fp}`;
    if (text.length > suffix.length && text.endsWith(suffix)) return text.slice(0, -suffix.length).trim();
  }
  return text;
}

/** Calm, honest copy for why Nearby on Wi-Fi is unavailable. */
export function nearbyUnavailableMessage(reason: string | null | undefined): string {
  if (reason === "tor_mode") return "Nearby Wi-Fi pairing is disabled in Tor mode";
  if (reason === "outbound_only") {
    return "Nearby Wi-Fi pairing needs this device to accept local connections, and it's set to outbound-only";
  }
  return "Nearby Wi-Fi pairing isn't available right now";
}

export function isPairSessionTerminal(state: PairSessionState): boolean {
  return (
    state === "completed" ||
    state === "failed" ||
    state === "cancelled" ||
    state === "burned" ||
    state === "expired"
  );
}

/** SAS sessions with something to show: a code to compare, or the other device to wait on. */
const SAS_SHEET_STATES: readonly PairSessionState[] = ["awaiting_confirm", "waiting_remote_confirm"];

/**
 * The Nearby pairing that needs this device's attention, skipping sessions
 * already dismissed or finished here. One that still needs this device's
 * approval wins over one waiting on the other device; then the soonest to expire.
 */
export function pickSasSession(
  sessions: readonly PairSessionInfo[] | null | undefined,
  handled: ReadonlySet<string> = new Set(),
): PairSessionInfo | null {
  const candidates = (sessions ?? []).filter(
    (session) =>
      session.mode === "sas" && SAS_SHEET_STATES.includes(session.state) && !handled.has(session.session_id),
  );
  candidates.sort(
    (a, b) =>
      SAS_SHEET_STATES.indexOf(a.state) - SAS_SHEET_STATES.indexOf(b.state) || a.expires_at - b.expires_at,
  );
  return candidates[0] ?? null;
}

/**
 * Whether the SAS sheet's "Also share my models & GPU back" starts ticked.
 * The initiator chose the role when it pressed Pair; a responder to an
 * inbound request starts unticked and opts in, so a request this device
 * didn't start never gets its models and GPU by default.
 */
export function sasShareBackDefault(session: Pick<PairSessionInfo, "role">): boolean {
  return session.role === "initiator";
}

/**
 * Whether approving this SAS pairing makes a Mutual Circle: the initiator
 * asked for one, and a responder ticked share-back and isn't in client mode.
 */
export function sasAcceptsMutual(
  session: Pick<PairSessionInfo, "role" | "mutual_requested">,
  shareBack: boolean,
  clientOnlyMode: boolean,
): boolean {
  return session.mutual_requested && (session.role === "initiator" || (shareBack && !clientOnlyMode));
}

export function findPairSession(
  sessions: readonly PairSessionInfo[] | null | undefined,
  sessionId: string | null | undefined,
): PairSessionInfo | null {
  if (!sessionId) return null;
  return (sessions ?? []).find((session) => session.session_id === sessionId) ?? null;
}

/**
 * Why a pairing ended without connecting, from this side's point of view:
 * the `inviter` showed a spoken code, the `joiner` typed one, `nearby` is SAS.
 */
export function pairFailureMessage(
  session: Pick<PairSessionInfo, "state" | "message">,
  side: "inviter" | "joiner" | "nearby",
): string {
  const detail = session.message?.trim();
  switch (session.state) {
    case "burned":
      return side === "inviter"
        ? "This code was locked after too many wrong tries."
        : "This code was locked after too many wrong tries. Ask for a new one.";
    case "expired":
      return side === "inviter"
        ? "This code expired before anyone used it."
        : side === "joiner"
          ? "This code expired. Ask for a new one."
          : "This pairing request expired.";
    case "cancelled":
      return side === "joiner"
        ? "The inviter cancelled this code. Ask for a new one."
        : "Pairing was cancelled.";
    case "failed":
      if (detail) return detail;
      return side === "joiner"
        ? "That code didn't work. Check it with the inviter and try again."
        : "Pairing failed.";
    default:
      return detail || "Pairing didn't finish.";
  }
}

export interface SharingSnapshot {
  providing: boolean;
  paused: boolean;
  publicDonate: boolean;
  gpuPooling: boolean;
  sharedModelCount: number;
  /** Preformatted total size of the shared models, e.g. "14 GB"; null when unknown. */
  sharedModelSize: string | null;
  circleDeviceCount: number;
}

/**
 * Who can run jobs on this computer. `public_only` is a legacy state (Public
 * Pool donation on, Trusted Circle sharing off) that no audience card selects.
 */
export type SharingAudience = "private" | "circle" | "public_only";

export function sharingAudience(s: Pick<SharingSnapshot, "providing" | "publicDonate">): SharingAudience {
  if (s.providing) return "circle";
  return s.publicDonate ? "public_only" : "private";
}

function plural(count: number, one: string, many: string): string {
  return `${count} ${count === 1 ? one : many}`;
}

/** One plain-English line describing what this computer shares right now. */
export function sharingSummary(s: SharingSnapshot): string {
  if (s.paused && (s.providing || s.publicDonate)) {
    return "Right now: paused — nobody else can run jobs here until you resume";
  }
  const publicPart = s.publicDonate ? "Public Pool on" : "Public Pool off";
  const audience = sharingAudience(s);
  if (audience === "private") return "Right now: private — only you use this computer";
  if (audience === "public_only") return `Right now: not sharing with your Circle · ${publicPart}`;
  const parts: string[] = [];
  if (s.sharedModelCount === 0) {
    parts.push("Circle sharing on, no models chosen yet");
  } else {
    const size = s.sharedModelSize ? ` (${s.sharedModelSize})` : "";
    const devices =
      s.circleDeviceCount === 0
        ? "your Circle"
        : plural(s.circleDeviceCount, "Circle device", "Circle devices");
    parts.push(`sharing ${plural(s.sharedModelCount, "model", "models")}${size} with ${devices}`);
  }
  if (s.circleDeviceCount === 0) parts.push("no devices paired yet");
  if (s.gpuPooling) parts.push("GPU pooling on");
  parts.push(publicPart);
  return `Right now: ${parts.join(" · ")}`;
}

export interface DesktopUpdateCheck {
  current_version: string;
  latest_tag: string;
  update_available: boolean;
  prerelease: boolean;
  release_url: string;
  asset_name: string | null;
  can_auto_install: boolean;
}

export interface DesktopUpdateInstall {
  tag: string;
  asset_name: string;
  sha256: string;
  installed: boolean;
  restart_required: boolean;
  downloaded_path: string | null;
  detail: string;
}

export interface UsbDriveInfo {
  device: string;
  short_id: string;
  name: string;
  size_bytes: number;
  protocol: string;
}

export interface BootImageInspection {
  path: string;
  file_name: string;
  size_bytes: number;
  sha256: string;
  valid_gpt_uefi: boolean;
  /** Set only on successful return from the native signed download command. */
  releaseVerified?: boolean;
  partition_label: string | null;
  error: string | null;
}

export interface LocalBootImageCandidate {
  path: string;
  file_name: string;
  size_bytes: number;
}

export interface BootUsbProgressEvent {
  stage: string;
  message: string;
  percent: number | null;
}

export interface BootUsbWriteResult {
  device: string;
  short_id: string;
  image_sha256: string;
  readback_sha256: string;
  bytes_written: number;
  ejected: boolean;
}

/**
 * Pure gate determining whether the Erase & Write action may be enabled.
 * Mirrors Rust-side safety checks: valid GPT UEFI image, selected drive large
 * enough for the image, exact short-ID confirmation, and no active operation.
 */
export function bootUsbCanFlash(
  image: BootImageInspection | null,
  drive: UsbDriveInfo | null,
  confirmInput: string,
  busy: boolean,
): boolean {
  if (busy || !image || !drive) return false;
  if (!image.valid_gpt_uefi) return false;
  if (drive.size_bytes < image.size_bytes) return false;
  return confirmInput.trim().toLowerCase() === drive.short_id.trim().toLowerCase();
}

export const lucidApi = {
  getOverview: () => invoke<OverviewPayload>("get_overview"),
  takeoverExistingEngine: () => invoke<OverviewPayload>("takeover_existing_engine"),
  getTelemetry: () => invoke<TelemetryPayload>("get_telemetry"),
  openMonitorWindow: () => invoke<void>("open_monitor_window"),
  getMonitorPanelOpen: () => invoke<boolean>("get_monitor_panel_open"),
  closeMonitorPanel: () => invoke<void>("close_monitor_panel"),
  setMonitorDocked: (docked: boolean) => invoke<void>("set_monitor_docked", { docked }),
  setMonitorAlwaysOnTop: (alwaysOnTop: boolean) =>
    invoke<void>("set_monitor_always_on_top", { alwaysOnTop }),
  getTheme: () => invoke<ThemePreference>("get_theme"),
  setTheme: (theme: ThemePreference) => invoke<ThemePreference>("set_theme", { theme }),
  checkForUpdate: () => invoke<DesktopUpdateCheck>("check_for_update"),
  installUpdate: (tag: string) => invoke<DesktopUpdateInstall>("install_update", { tag }),
  refreshProbe: () => invoke<SystemProbe>("refresh_probe"),
  setProvidePermission: (
    modelName: string,
    enable: boolean,
    confirmPermission: boolean,
    makeAvailableLocally?: boolean,
    localPath?: string | null,
    purgeStorage?: boolean
  ) =>
    invoke<ProvideResponse>("set_provide_permission", {
      modelName,
      enable,
      confirmPermission,
      makeAvailableLocally: makeAvailableLocally ?? null,
      localPath: localPath ?? null,
      purgeStorage: purgeStorage ?? false,
    }),
  pullModel: (model: string, cid?: string | null) =>
    invoke<{ status: string; model_id: string; cid: string; size_bytes: number }>("pull_model", {
      model,
      cid: cid ?? null,
    }),
  activateChatModel: (model: string, localOnly: boolean, unloadOthers = true) =>
    invoke<{
      status: "loaded" | "remote" | "ready" | "cancelled" | string;
      model: string;
      route?: string;
      resident_models?: string[];
    }>("activate_chat_model", {
      model,
      localOnly,
      unloadOthers,
    }),
  cancelModelActivation: () =>
    invoke<{ status: string }>("cancel_model_activation"),
  getStarterModels: () => invoke<StarterModelsStatus>("get_starter_models"),
  downloadStarterModel: (id: string, verifyOnly = false) =>
    invoke<StarterModelsStatus>("download_starter_model", { id, verifyOnly }),
  cancelStarterModelDownload: () =>
    invoke<StarterModelsStatus>("cancel_starter_model_download"),
  removeStarterModel: (id: string) => invoke<StarterModelsStatus>("remove_starter_model", { id }),
  setupRuntime: (action: "pin_detected" | "download_pinned", confirmPermission: boolean) =>
    invoke<{ detail: string; runtime: RuntimeBinaryStatus }>("setup_runtime", {
      action,
      confirmPermission,
    }),
  addModelFolder: (path: string) => invoke<OverviewPayload>("add_model_folder", { path }),
  removeModelFolder: (path: string) => invoke<OverviewPayload>("remove_model_folder", { path }),
  chooseModelStorageDir: () => invoke<OverviewPayload | null>("choose_model_storage_dir"),
  resetModelStorageDir: () => invoke<OverviewPayload>("reset_model_storage_dir"),
  openAboutLink: (key: "github" | "donate" | "website") =>
    invoke<void>("open_about_link", { key }),
  updateSettings: (settings: {
    onboarding_completed?: boolean;
    auto_discover_local_models?: boolean;
    providing_enabled?: boolean;
    public_consume_enabled?: boolean;
    public_consume_apps_enabled?: boolean;
    public_donate_enabled?: boolean;
    public_donate_cluster_models?: boolean;
    public_donate_bridged_capabilities?: boolean;
    manual_pause?: boolean;
    auto_pause_on_battery?: boolean;
    thermal_limit_c?: number | null;
    cluster_enabled?: boolean;
    cluster_rpc_peers?: string[];
    cluster_tensor_split?: string | null;
    cluster_helper_budget_bytes?: number | null;
    disk_budget_bytes?: number | null;
    device_name?: string | null;
    peer_labels?: Record<string, string>;
    cluster_auto_split?: boolean;
    cluster_spread_mode?: ClusterSpreadMode;
    cluster_pause_on_relayed?: boolean;
    cluster_exclude_local?: boolean;
    cluster_gpu_order?: string[];
    chat_app_url?: string;
    llama_ctx_size?: number;
    llama_kv_cache_q8?: boolean;
    chat_max_output_tokens?: number;
    chat_auto_compact?: boolean;
    chat_image_tool_enabled?: boolean;
    chat_sidebar_open?: boolean;
  }) => invoke<DaemonStatus>("update_settings", { settings }),
  getPopoverState: () => invoke<PopoverStatePayload>("get_popover_state"),
  toggleSharing: (enabled: boolean) => invoke<DaemonStatus>("toggle_sharing", { enabled }),
  completeOnboarding: (args: {
    sharing_enabled: boolean;
    memory_budget_bytes: number | null;
    disk_budget_bytes: number | null;
    device_name: string | null;
    public_consume_enabled?: boolean;
  }) => invoke<OverviewPayload>("complete_onboarding", { args }),
  popoverAction: (
    action:
      | "open_main"
      | "open_chat"
      | "open_monitor"
      | "open_pair"
      | "open_onboarding"
      | "open_settings"
      | "quit"
  ) => invoke<void>("popover_action", { action }),
  getLaunchAtLogin: () => invoke<boolean>("get_launch_at_login"),
  setLaunchAtLogin: (enabled: boolean) => invoke<boolean>("set_launch_at_login", { enabled }),
  createInvite: (ttlSeconds = 1800, mutual = false) =>
    invoke<InviteResponse>("create_invite", { ttlSeconds, mutual }),
  inspectInvite: (invitation: string) =>
    invoke<InviteInspection>("inspect_invite", { invitation }),
  joinInvite: (invitation: string, acceptMutual = false) =>
    invoke<EnrollmentStatus>("join_invite", { invitation, acceptMutual }),
  /**
   * Nearby LUCID devices on this Wi-Fi. `true` makes this device discoverable
   * for 120 s (repeat to extend), `false` stops it, omitted leaves it as is.
   */
  listNearbyPeers: (discoverable?: boolean) =>
    invoke<NearbyPeersResponse>("list_nearby_peers", { discoverable: discoverable ?? null }),
  startNearbyPair: (peerId: string, mutual: boolean) =>
    invoke<PairSessionInfo>("start_nearby_pair", { peerId, mutual }),
  getPendingPairs: () => invoke<PendingPairsResponse>("get_pending_pairs"),
  confirmPair: (sessionId: string, approve: boolean, acceptMutual: boolean) =>
    invoke<PairSessionInfo>("confirm_pair", { sessionId, approve, acceptMutual }),
  createPairCode: (mutual: boolean) => invoke<PairSessionInfo>("create_pair_code", { mutual }),
  joinPairCode: (code: string, acceptMutual: boolean) =>
    invoke<PairSessionInfo>("join_pair_code", { code, acceptMutual }),
  cancelPair: (sessionId: string) => invoke<{ ok: boolean }>("cancel_pair", { sessionId }),
  revokePeer: (peerId: string) => invoke<Record<string, unknown>>("revoke_peer", { peerId }),
  openChat: (modelId: string) => invoke<void>("open_chat", { modelId }),
  restartDaemon: () => invoke<OverviewPayload>("restart_daemon"),
  getClusterStatus: () => invoke<ClusterStatusResponse>("get_cluster_status"),
  rebalanceCluster: () => invoke<ClusterStatus>("rebalance_cluster"),
  setClusterModelPin: (model: string, pinned: boolean) =>
    invoke<ClusterPinResponse>("set_cluster_model_pin", { model, pinned }),
  discoverLocalBootImages: () => invoke<LocalBootImageCandidate[]>("discover_local_boot_images"),
  listBootUsbDrives: (allowLarge = false) =>
    invoke<UsbDriveInfo[]>("list_boot_usb_drives", { allowLarge }),
  pickBootUsbImage: () => invoke<BootImageInspection | null>("pick_boot_usb_image"),
  downloadVerifiedBootImage: async (): Promise<BootImageInspection> => {
    const image = await invoke<BootImageInspection>("download_verified_boot_image");
    if (!image.valid_gpt_uefi || image.error || !/^[a-f0-9]{64}$/.test(image.sha256)) {
      throw new Error("The downloaded image failed verification.");
    }
    return { ...image, releaseVerified: true };
  },
  inspectBootUsbImage: (path: string) =>
    invoke<BootImageInspection>("inspect_boot_usb_image", { path }),
  writeBootUsbImage: (args: {
    imagePath: string;
    expectedSha256: string;
    device: string;
    confirmShortId: string;
    allowLarge: boolean;
    ejectAfter: boolean;
  }) =>
    invoke<BootUsbWriteResult>("write_boot_usb_image", {
      imagePath: args.imagePath,
      expectedSha256: args.expectedSha256,
      device: args.device,
      confirmShortId: args.confirmShortId,
      allowLarge: args.allowLarge,
      ejectAfter: args.ejectAfter,
    }),
};
