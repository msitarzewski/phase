import { invoke } from "@tauri-apps/api/core";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import type { TrustLabel } from "./api";

export type ChatRole = "system" | "user" | "assistant" | "tool";

export interface ChatToolFunction {
  index?: number;
  name: string;
  arguments: Record<string, unknown> | unknown;
}

export interface ChatToolCall {
  id: string;
  function: ChatToolFunction;
}

export interface ChatRequestMessage {
  role: ChatRole;
  content: string;
  images?: string[];
  tool_calls?: ChatToolCall[];
  tool_call_id?: string;
}

/** `X-Lucid-Route`: who ran a reply. */
export type RouteClass =
  | "local"
  | "trusted-circle"
  | "trusted-circle-sharded"
  | "public-pool"
  | "unknown";

/** `X-Lucid-Verification`: what was verified about a reply. */
export type VerificationState =
  | "local"
  | "receipt-verified"
  | "canary-qualified"
  | "spot-checked"
  | "unknown";

type LegacyRoutedVia = "local" | "peer" | "trusted-circle-sharded" | "unknown";

export interface ChatEvidence {
  /** Legacy `X-Lucid-Routed-Via`, kept for older daemons and saved chats. */
  routed_via: LegacyRoutedVia | null;
  receipt_verified: boolean | null;
  /** Legacy `X-Lucid-Trust-Label`. */
  trust_label: TrustLabel | null;
  route: RouteClass;
  /** Never more than `route` and the receipt earned. */
  verification: VerificationState;
}

/** Shown whenever a chat uses a Public Pool model or route. */
export const PUBLIC_POOL_DISCLOSURE =
  "Public Pool · Pseudonymous — a volunteer provider can read this conversation";

/** Recorded on any tool call a Public Pool or unverified reply asks for. */
export const PUBLIC_TOOL_REFUSAL =
  "Refused: tools never run on this device for Public Pool or unverified replies.";

const ROUTE_CLASSES: readonly RouteClass[] = [
  "local",
  "trusted-circle",
  "trusted-circle-sharded",
  "public-pool",
  "unknown",
];
const VERIFICATION_STATES: readonly VerificationState[] = [
  "local",
  "receipt-verified",
  "canary-qualified",
  "spot-checked",
  "unknown",
];
const LEGACY_ROUTED_VIA: readonly LegacyRoutedVia[] = ["local", "peer", "trusted-circle-sharded", "unknown"];
const TRUST_LABELS: readonly TrustLabel[] = [
  "local",
  "remote-pending",
  "remote-receipt-verified",
  "remote-spot-checked",
  "trusted-circle-sharded",
];

function allowlisted<T extends string>(value: unknown, allowed: readonly T[]): T | null {
  return typeof value === "string" && (allowed as readonly string[]).includes(value) ? (value as T) : null;
}

/** Exact match only: anything else is `unknown`, never `local`. */
export function parseRouteClass(value: unknown): RouteClass {
  return allowlisted(value, ROUTE_CLASSES) ?? "unknown";
}

/** Exact match only: anything else is `unknown`. */
export function parseVerificationState(value: unknown): VerificationState {
  return allowlisted(value, VERIFICATION_STATES) ?? "unknown";
}

/**
 * Route from a legacy `routed_via`. Before the Public Pool, a remote `peer`
 * was a Trusted Circle or operator-pinned peer.
 */
export function legacyRoute(routedVia: unknown): RouteClass {
  switch (routedVia) {
    case "local":
      return "local";
    case "peer":
      return "trusted-circle";
    case "trusted-circle-sharded":
      return "trusted-circle-sharded";
    default:
      return "unknown";
  }
}

/** The claim a legacy trust label makes; {@link earnedVerification} decides it. */
export function legacyVerification(trustLabel: unknown): VerificationState {
  switch (trustLabel) {
    case "local":
      return "local";
    case "remote-receipt-verified":
    case "trusted-circle-sharded":
      return "receipt-verified";
    case "remote-spot-checked":
      return "spot-checked";
    default:
      return "unknown";
  }
}

/**
 * `claimed` when `route` could have earned it with this receipt result,
 * otherwise `unknown`. Mirrors the native check, so a saved or edited chat
 * can never show more than its route earned.
 */
export function earnedVerification(
  route: RouteClass,
  claimed: VerificationState,
  receiptVerified: boolean | null | undefined,
): VerificationState {
  const remote = route === "trusted-circle" || route === "public-pool";
  let earned: boolean;
  switch (claimed) {
    case "local":
      earned = route === "local";
      break;
    case "receipt-verified":
      earned = (remote || route === "trusted-circle-sharded") && receiptVerified === true;
      break;
    case "spot-checked":
      earned = remote && receiptVerified === true;
      break;
    case "canary-qualified":
      earned = route === "public-pool" && receiptVerified !== false;
      break;
    default:
      earned = false;
  }
  return earned ? claimed : "unknown";
}

/** Tools run on this device only for replies from a known, non-public route. */
export function routePermitsLocalTools(route: RouteClass): boolean {
  return route === "local" || route === "trusted-circle" || route === "trusted-circle-sharded";
}

export function routeLabel(route: RouteClass): string {
  switch (route) {
    case "local":
      return "Local";
    case "trusted-circle":
      return "Trusted Circle";
    case "trusted-circle-sharded":
      return "Trusted Circle · Sharded";
    case "public-pool":
      return "Public Pool";
    default:
      return "Unknown";
  }
}

export function verificationLabel(verification: VerificationState): string {
  switch (verification) {
    case "local":
      return "Local";
    case "receipt-verified":
      return "Receipt Verified";
    case "canary-qualified":
      return "Canary Qualified";
    case "spot-checked":
      return "Spot-Checked";
    default:
      return "Unverified";
  }
}

interface WireChatEvidence {
  routed_via?: unknown;
  receipt_verified?: unknown;
  trust_label?: unknown;
  route?: unknown;
  verification?: unknown;
}

function receiptOf(value: unknown): boolean | null {
  return value === true ? true : value === false ? false : null;
}

/**
 * Evidence from the native layer, re-checked: route and verification are
 * allowlisted (legacy fields fill in when absent) and verification must be
 * earned.
 */
export function normalizeEvidence(raw: WireChatEvidence | null | undefined): ChatEvidence | null {
  if (!raw || typeof raw !== "object") return null;
  const receipt = receiptOf(raw.receipt_verified);
  const route = raw.route != null ? parseRouteClass(raw.route) : legacyRoute(raw.routed_via);
  const claimed =
    raw.verification != null ? parseVerificationState(raw.verification) : legacyVerification(raw.trust_label);
  return {
    routed_via: allowlisted(raw.routed_via, LEGACY_ROUTED_VIA),
    receipt_verified: receipt,
    trust_label: allowlisted(raw.trust_label, TRUST_LABELS),
    route,
    verification: earnedVerification(route, claimed, receipt),
  };
}

type StoredEvidence = NonNullable<StoredChatMessage["evidence"]>;

/**
 * Saved chats keep the route in `routed_via` and the verification in
 * `trust_label`, so a Public Pool chat stays Public Pool after reload.
 */
export function storeEvidence(evidence: ChatEvidence): StoredEvidence {
  return {
    routed_via: evidence.route,
    receipt_verified: evidence.receipt_verified,
    trust_label: evidence.verification,
  };
}

function storedRoute(value: unknown): RouteClass {
  return value === "peer" ? "trusted-circle" : parseRouteClass(value);
}

function storedVerification(value: unknown): VerificationState {
  const current = allowlisted(value, VERIFICATION_STATES);
  return current ?? legacyVerification(value);
}

/** Read saved evidence in either the current or the legacy shape. */
export function restoreStoredEvidence(stored: StoredChatMessage["evidence"]): ChatEvidence | null {
  if (!stored || typeof stored !== "object") return null;
  const receipt = receiptOf(stored.receipt_verified);
  const route = storedRoute(stored.routed_via);
  return {
    routed_via: allowlisted(stored.routed_via, LEGACY_ROUTED_VIA),
    receipt_verified: receipt,
    trust_label: allowlisted(stored.trust_label, TRUST_LABELS),
    route,
    verification: earnedVerification(route, storedVerification(stored.trust_label), receipt),
  };
}

/**
 * A chat is Public Pool once its model is a Public Pool model or any reply
 * came from the pool, and it stays so: its tool output must never reach a
 * volunteer provider.
 */
export function isPublicPoolChat(
  model: string | null | undefined,
  publicPoolModels: readonly string[],
  evidence: Iterable<ChatEvidence | null | undefined>,
): boolean {
  if (model && publicPoolModels.includes(model)) return true;
  for (const ev of evidence) {
    if (ev?.route === "public-pool") return true;
  }
  return false;
}

/** How far a reply left this device: higher is more exposed. */
const ROUTE_EXPOSURE: Record<RouteClass, number> = {
  local: 0,
  "trusted-circle-sharded": 1,
  "trusted-circle": 2,
  unknown: 3,
  "public-pool": 4,
};

/** Higher is weaker. */
const VERIFICATION_WEAKNESS: Record<VerificationState, number> = {
  local: 0,
  "spot-checked": 1,
  "receipt-verified": 2,
  "canary-qualified": 3,
  unknown: 4,
};

/**
 * Merge the evidence of finished rounds (tool rounds, continuations) of one
 * assistant turn: the most exposed route wins, then the weakest verification,
 * so a later local or verified round never upgrades the whole turn. Within a
 * round, the terminal evidence replaces the evidence its chunks carried.
 */
export function mergeTurnEvidence(
  prev: ChatEvidence | null | undefined,
  next: ChatEvidence | null | undefined,
): ChatEvidence | null {
  if (!prev) return next ?? null;
  if (!next) return prev;
  const exposure = ROUTE_EXPOSURE[prev.route] - ROUTE_EXPOSURE[next.route];
  if (exposure !== 0) return exposure > 0 ? prev : next;
  return VERIFICATION_WEAKNESS[prev.verification] > VERIFICATION_WEAKNESS[next.verification] ? prev : next;
}

interface ChatChunk {
  request_id: string;
  delta: string;
  /** Normalized with {@link normalizeEvidence} before the caller sees it. */
  evidence: ChatEvidence | null;
  /** Derived natively from structured queue fields; never remote free text. */
  status_message?: string | null;
}

export interface ChatUsage {
  prompt_tokens?: number | null;
  completion_tokens?: number | null;
  eval_duration_ms?: number | null;
  total_duration_ms?: number | null;
  commitment?: string | null;
}

export interface ChatDone {
  request_id: string;
  cancelled: boolean;
  evidence: ChatEvidence | null;
  tool_calls: ChatToolCall[];
  usage?: ChatUsage | null;
  /** `length` when the reply stopped at the output token limit. */
  done_reason?: "length" | "stop" | null;
}

export interface StreamChatOptions {
  /** Lowers (never raises) the reply length configured in Settings. */
  maxOutputTokens?: number;
  /**
   * A Public Pool turn: no tools are offered, tool history is not sent, and
   * the native layer refuses any tool call the reply asks for.
   */
  publicPool?: boolean;
}

interface ChatError {
  request_id: string;
  message: string;
}

export interface ChatHistoryConfig {
  enabled: boolean;
  tor_locked: boolean;
  thread_count: number;
}

export interface StoredToolCallRecord {
  id: string;
  name: string;
  arguments: unknown;
  source?: string | null;
  status?: string | null;
  output?: string | null;
}

export interface StoredChatMessage {
  role: string;
  content: string;
  images?: string[];
  in_history: boolean;
  evidence?: {
    routed_via?: string | null;
    receipt_verified?: boolean | null;
    trust_label?: string | null;
  } | null;
  shard_summary?: string | null;
  tool_calls?: StoredToolCallRecord[];
  model?: string | null;
  prompt_tokens?: number | null;
  completion_tokens?: number | null;
  eval_duration_ms?: number | null;
  total_duration_ms?: number | null;
  commitment?: string | null;
  /** `compaction` marks a summary that stands in for earlier turns. */
  kind?: "compaction" | null;
  /** The reply stopped at the output token limit. */
  truncated?: boolean;
}

export interface StoredChatThread {
  id: string;
  title: string;
  model: string;
  folder?: string | null;
  pinned?: boolean;
  created_at_ms: number;
  updated_at_ms: number;
  messages: StoredChatMessage[];
}

export interface ChatThreadSummary {
  id: string;
  title: string;
  model: string;
  folder?: string | null;
  pinned?: boolean;
  created_at_ms: number;
  updated_at_ms: number;
  message_count: number;
  preview: string;
  match_snippet: string | null;
}

export interface BuiltinToolsConfig {
  date_time: boolean;
  calculate: boolean;
  web_search: boolean;
  web_fetch: boolean;
  local_files: boolean;
  allowed_folders: string[];
  auto_approve_safe_tools: boolean;
}

export interface SkillDefinition {
  id: string;
  name: string;
  trigger: string;
  description: string;
  instructions: string;
  enabled: boolean;
  attached_tools: string[];
}

export type McpTransport = "stdio" | "http";

export interface McpToolAnnotations {
  title?: string | null;
  readOnlyHint?: boolean | null;
  destructiveHint?: boolean | null;
  idempotentHint?: boolean | null;
  openWorldHint?: boolean | null;
}

export interface McpDiscoveredTool {
  name: string;
  title?: string | null;
  description: string;
  input_schema: unknown;
  output_schema?: unknown;
  annotations?: McpToolAnnotations | null;
  enabled: boolean;
}

export interface McpServerConfig {
  id: string;
  name: string;
  transport?: McpTransport;
  command: string;
  args: string[];
  env: Record<string, string>;
  url?: string;
  headers?: Record<string, string>;
  enabled: boolean;
  discovered_tools: McpDiscoveredTool[];
  last_status: string | null;
  protocol_version?: string | null;
  server_instructions?: string | null;
  tools_cache_ttl_ms?: number | null;
  preferred_browser_executable?: string | null;
}

export interface ActiveToolSpec {
  name: string;
  display_name: string;
  source: string;
  safe_auto_approve: boolean;
  definition: unknown;
}

export interface NodeRuntimeStatus {
  available: boolean;
  source: "managed" | "system" | "none" | string;
  managed_installed_version: string | null;
  managed_target_version: string;
  managed_codename: string;
  managed_eol: string;
  update_available: boolean;
  target_supported: boolean;
  active_npx_path: string | null;
}

export interface ToolsHubSnapshot {
  state: {
    builtins: BuiltinToolsConfig;
    skills: SkillDefinition[];
    mcp_servers: McpServerConfig[];
    system_prompt?: string;
    always_allowed_tools?: string[];
    always_allow_all_tools?: boolean;
  };
  tor_active: boolean;
  mcp_locked_by_tor: boolean;
  active_tool_definitions: ActiveToolSpec[];
  node_runtime: NodeRuntimeStatus;
}

export interface ToolApprovalsPatch {
  always_allowed_tools?: string[];
  add_always_allowed_tool?: string;
  remove_always_allowed_tool?: string;
  always_allow_all_tools?: boolean;
}

export interface ExternalMcpCandidate {
  source_app: string;
  name: string;
  transport?: McpTransport;
  command: string;
  args: string[];
  env_keys: string[];
  env: Record<string, string>;
  url?: string;
  headers?: Record<string, string>;
}

export interface DetectedChromiumBrowser {
  id: string;
  name: string;
  executable_path: string;
  supports_auto_connect: boolean;
}

export interface ChromiumBrowsersInfo {
  browsers: DetectedChromiumBrowser[];
  persistent_profile_dir: string;
  platform: string;
}

export interface BrowserLaunchOutcome {
  already_running: boolean;
  browser_name: string;
  cdp_url: string;
  profile_dir: string;
}

export interface ToolExecutionResult {
  ok: boolean;
  output: string;
  source: string;
}

export function newUuid(): string {
  if (typeof crypto !== "undefined" && typeof crypto.randomUUID === "function") {
    return crypto.randomUUID();
  }
  const bytes = crypto.getRandomValues(new Uint8Array(16));
  bytes[6] = (bytes[6]! & 0x0f) | 0x40;
  bytes[8] = (bytes[8]! & 0x3f) | 0x80;
  const hex = Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
  return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

export async function streamChatMessage(
  model: string,
  messages: ChatRequestMessage[],
  localOnly: boolean,
  signal: AbortSignal,
  onChunk: (chunk: ChatChunk) => void,
  tools?: unknown[],
  options?: StreamChatOptions,
): Promise<ChatDone> {
  const requestId = newUuid();
  const window = getCurrentWebviewWindow();
  const unlisten: UnlistenFn[] = [];
  let finish!: (result: ChatDone | ChatError) => void;
  const terminal = new Promise<ChatDone | ChatError>((resolve) => {
    finish = resolve;
  });
  const cancel = () => {
    void invoke("cancel_chat_message", { requestId }).catch(() => {
      finish({ request_id: requestId, message: "Couldn’t stop the reply. Try again." });
    });
  };

  try {
    // Subscribe before starting so even an immediate response reaches this turn.
    unlisten.push(
      await window.listen<ChatChunk>("lucid://chat-chunk", ({ payload }) => {
        if (payload.request_id === requestId) {
          onChunk({ ...payload, evidence: normalizeEvidence(payload.evidence) });
        }
      }),
    );
    unlisten.push(
      await window.listen<ChatDone>("lucid://chat-done", ({ payload }) => {
        if (payload.request_id === requestId) {
          finish({ ...payload, evidence: normalizeEvidence(payload.evidence) });
        }
      }),
    );
    unlisten.push(
      await window.listen<ChatError>("lucid://chat-error", ({ payload }) => {
        if (payload.request_id === requestId) finish(payload);
      }),
    );
    if (signal.aborted) {
      return { request_id: requestId, cancelled: true, evidence: null, tool_calls: [] };
    }

    const publicPool = options?.publicPool === true;
    await invoke("send_chat_message", {
      requestId,
      model,
      messages,
      localOnly,
      tools: !publicPool && tools && tools.length > 0 ? tools : null,
      maxOutputTokens: options?.maxOutputTokens ?? null,
      publicPool,
    });
    // Wait for the native command to register the request before asking it to stop.
    signal.addEventListener("abort", cancel, { once: true });
    if (signal.aborted) cancel();

    const result = await terminal;
    if ("message" in result) throw new Error(result.message);
    return {
      ...result,
      tool_calls: result.tool_calls ?? [],
    };
  } finally {
    signal.removeEventListener("abort", cancel);
    for (const stop of unlisten) stop();
  }
}

export const chatHistoryApi = {
  getConfig: () => invoke<ChatHistoryConfig>("get_chat_history_config"),
  setEnabled: (enabled: boolean) => invoke<ChatHistoryConfig>("set_chat_history_enabled", { enabled }),
  listThreads: (query?: string) =>
    invoke<ChatThreadSummary[]>("list_chat_threads", { query: query?.trim() || null }),
  loadThread: (threadId: string) => invoke<StoredChatThread>("load_chat_thread", { threadId }),
  saveThread: (thread: StoredChatThread) => invoke<StoredChatThread>("save_chat_thread", { thread }),
  renameThread: (threadId: string, title: string) =>
    invoke<ChatThreadSummary>("rename_chat_thread", { threadId, title }),
  deleteThread: (threadId: string) => invoke<void>("delete_chat_thread", { threadId }),
  clearAll: () => invoke<void>("clear_chat_history"),
  listFolders: () => invoke<string[]>("list_chat_folders"),
  createFolder: (name: string) => invoke<string[]>("create_chat_folder", { name }),
  renameFolder: (oldName: string, newName: string) =>
    invoke<string[]>("rename_chat_folder", { oldName, newName }),
  deleteFolder: (name: string) => invoke<string[]>("delete_chat_folder", { name }),
  moveThread: (threadId: string, opts: { folder?: string | null; pinned?: boolean }) =>
    invoke<ChatThreadSummary>("move_chat_thread", {
      threadId,
      updateFolder: "folder" in opts,
      folder: "folder" in opts ? (opts.folder ?? null) : null,
      pinned: "pinned" in opts ? opts.pinned : null,
    }),
};

export const toolsHubApi = {
  get: () => invoke<ToolsHubSnapshot>("get_tools_hub"),
  updateBuiltins: (builtins: BuiltinToolsConfig, pickApprovedFolder?: boolean) =>
    invoke<ToolsHubSnapshot>("update_builtin_tools", {
      builtins,
      pickApprovedFolder: pickApprovedFolder ?? false,
    }),
  updateToolApprovals: (patch: ToolApprovalsPatch) =>
    invoke<ToolsHubSnapshot>("update_tool_approvals", { patch }),
  updateSystemPrompt: (systemPrompt: string) =>
    invoke<ToolsHubSnapshot>("update_system_prompt", { systemPrompt }),
  saveSkill: (skill: SkillDefinition) => invoke<ToolsHubSnapshot>("save_skill", { skill }),
  deleteSkill: (skillId: string) => invoke<ToolsHubSnapshot>("delete_skill", { skillId }),
  importSkillFile: () => invoke<ToolsHubSnapshot | null>("import_skill_file"),
  saveMcpServer: (server: McpServerConfig) =>
    invoke<ToolsHubSnapshot>("save_mcp_server", { server }),
  deleteMcpServer: (serverId: string) => invoke<ToolsHubSnapshot>("delete_mcp_server", { serverId }),
  testMcpServer: (serverId: string) => invoke<ToolsHubSnapshot>("test_mcp_server", { serverId }),
  detectChromiumBrowsers: () => invoke<ChromiumBrowsersInfo>("detect_chromium_browsers"),
  launchChromiumBrowser: (executablePath?: string | null, cdpUrl?: string | null) =>
    invoke<BrowserLaunchOutcome>("launch_chromium_browser", {
      executablePath: executablePath?.trim() || null,
      cdpUrl: cdpUrl?.trim() || null,
    }),
  installOrUpdateManagedNodeRuntime: () =>
    invoke<ToolsHubSnapshot>("install_or_update_managed_node_runtime"),
  removeManagedNodeRuntime: () => invoke<ToolsHubSnapshot>("remove_managed_node_runtime"),
  discoverExternalMcp: () => invoke<ExternalMcpCandidate[]>("discover_external_mcp_servers"),
  executeTool: (toolName: string, argumentsObj: unknown) =>
    invoke<ToolExecutionResult>("execute_chat_tool", { toolName, arguments: argumentsObj }),
};
