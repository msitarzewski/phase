import { invoke } from "@tauri-apps/api/core";
import type { UnlistenFn } from "@tauri-apps/api/event";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import type { TrustLabel } from "./api";
import { artifactKind, bytesMatchMime, isBase64 } from "./capabilityArtifacts.ts";
import { fitWireToBudget, toolRoom, type FitOptions, type FitResult } from "./contextManager.ts";
import type {
  McpContextCatalog,
  McpPromptGetResult,
  McpResourceReadResult,
  StoredMcpContextRef,
} from "./mcpContext.ts";
import type { McpInputRequired, McpResponses } from "./mcpElicitation.ts";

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
  /** Function name for `role: "tool"` messages (needed by Gemma 4 and similar Jinja templates). */
  name?: string;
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
      earned =
        route === "local" ||
        (route === "trusted-circle-sharded" && receiptVerified !== false);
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

/**
 * Route-aware verification label: a locally coordinated Trusted Circle sharded
 * reply runs its coordinator on this device (Noise-authenticated RPC to helper
 * GPUs) rather than single-device local execution.
 */
export function evidenceVerificationLabel(
  ev: Pick<ChatEvidence, "route" | "verification">,
): string {
  if (ev.route === "trusted-circle-sharded" && ev.verification === "local") {
    return "Local Coordinator";
  }
  return verificationLabel(ev.verification);
}

/** Whether the reply's provenance earned a verified / locally coordinated state. */
export function isEvidenceVerified(
  ev: Pick<ChatEvidence, "route" | "verification">,
): boolean {
  return (
    ev.verification === "receipt-verified" ||
    ev.verification === "spot-checked" ||
    ev.verification === "canary-qualified" ||
    (ev.route === "trusted-circle-sharded" && ev.verification === "local")
  );
}

/** Compact badge copy for the provenance drawer showing invoked vs. offered tools. */
export function formatProvenanceToolsBadge(
  calledCount: number,
  offeredCount: number | null | undefined,
): string | null {
  const called = Math.max(0, Math.floor(calledCount));
  const offered =
    typeof offeredCount === "number" && Number.isFinite(offeredCount) && offeredCount >= 0
      ? Math.floor(offeredCount)
      : null;
  if (called > 0) {
    return offered != null && offered > 0
      ? `Tools: ${called} called (${offered} offered)`
      : `Tools: ${called} called`;
  }
  if (offered == null) return null;
  if (offered === 0) return "Tools: none offered";
  return `Tools: 0 called (${offered} offered)`;
}

export interface ProvenanceToolEntry {
  name: string;
  status: string;
}

export interface ProvenanceRecord {
  route: RouteClass;
  verification: VerificationState;
  receipt_verified: boolean | null;
  model: string | null;
  sharded_gpus: string | null;
  tools_offered: number | null;
  tools_called: number;
  tools_invoked: ProvenanceToolEntry[];
  spec: "phase-receipt:v1";
}

/** Sanitized provenance record: route & tool-count facts only, never prompts, replies, args, outputs, device names or tokens. */
export function buildProvenanceRecord(input: {
  evidence?: ChatEvidence | null;
  model?: string | null;
  shardSummary?: string | null;
  toolsOffered?: number | null;
  toolActivities?: ReadonlyArray<{ name: string; status: string }> | null;
}): ProvenanceRecord {
  const ev = input.evidence ?? null;
  const gpuMatch = input.shardSummary?.match(/^(\d+-GPU)/);
  const invoked = (input.toolActivities ?? []).map((t) => ({
    name: t.name,
    status: t.status,
  }));
  const offered =
    typeof input.toolsOffered === "number" &&
    Number.isFinite(input.toolsOffered) &&
    input.toolsOffered >= 0
      ? Math.floor(input.toolsOffered)
      : null;
  return {
    route: ev?.route ?? "unknown",
    verification: ev?.verification ?? "unknown",
    receipt_verified: ev?.receipt_verified ?? null,
    model: input.model ?? null,
    sharded_gpus: gpuMatch ? gpuMatch[1] : input.shardSummary ? "sharded" : null,
    tools_offered: offered,
    tools_called: invoked.length,
    tools_invoked: invoked,
    spec: "phase-receipt:v1",
  };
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

/** What a turn was built for: its prompt, tools and history fit nothing else. */
export interface TurnScope {
  model: string;
  publicPool: boolean;
}

/**
 * Why a turn built for `scope` must not send again, or null. The list of
 * models refreshes while a turn waits, for an approval or a summary, and can
 * then name a Public Pool model where a private one was.
 */
export function turnScopeProblem(scope: TurnScope, now: TurnScope): string | null {
  if (scope.publicPool === now.publicPool && scope.model === now.model) return null;
  return !scope.publicPool && now.publicPool
    ? `Stopped before sending anything more: this chat was private, and ${now.model || "its model"} now runs on the Public Pool. Choose a model and send again.`
    : "Stopped before sending anything more: the model for this chat changed. Check the selected model and send again.";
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
  /**
   * The chat holds audio or PDF attachments (`chatHasFileAttachments`), so the
   * native layer refuses the Public Pool too, not only the composer.
   */
  hasAttachments?: boolean;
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

/** An audio or PDF attachment as stored: metadata only, never the bytes. */
export interface StoredChatAttachment {
  ref: string;
  name: string;
  mime: string;
  byte_len: number;
}

export interface StoredChatMessage {
  role: string;
  content: string;
  images?: string[];
  /** Audio and PDF attachment metadata on user messages. */
  attachments?: StoredChatAttachment[];
  /** MCP resources and prompts attached to a user message: metadata only, never their text. */
  mcp_context?: StoredMcpContextRef[];
  in_history: boolean;
  evidence?: {
    routed_via?: string | null;
    receipt_verified?: boolean | null;
    trust_label?: string | null;
  } | null;
  shard_summary?: string | null;
  tool_calls?: StoredToolCallRecord[];
  tools_offered?: number | null;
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
  /** Sticky even if an interrupted turn or compaction leaves no visible MCP chips. */
  mcp_private?: boolean;
  messages: StoredChatMessage[];
}

/** Only a previously committed continuation survives Stop as a cut-off reply. */
export function replyTruncated(doneReason: string | null, cancelled: boolean, continuation: boolean): boolean {
  return cancelled ? continuation : doneReason === "length";
}

/** A partial, uncommitted reply must never become history through Continue. */
export function canContinueReply(message: { role: string; inHistory: boolean; truncated?: boolean }): boolean {
  return message.role === "assistant" && message.inHistory && message.truncated === true;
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

/** The discovered resources and prompts (`McpContextCatalog`) are Rust-owned: a save never changes them. */
export interface McpServerConfig extends McpContextCatalog {
  id: string;
  name: string;
  readonly mcp_revision?: string;
  transport?: McpTransport;
  command: string;
  args: string[];
  env: Record<string, string>;
  url?: string;
  headers?: Record<string, string>;
  oauth_client_id?: string | null;
  // Only connection status crosses IPC. Rust owns OAuth credentials.
  readonly oauth_store_unreadable?: boolean;
  readonly oauth_connected?: boolean;
  readonly oauth_requires_auth?: boolean;
  readonly oauth_scope?: string | null;
  readonly oauth_expires_at_ms?: number | null;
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
  /** Rust's answer, from the tool's original name: never offer "Always". */
  never_always: boolean;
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
  input_required?: McpInputRequired;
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
      hasAttachments: options?.hasAttachments === true,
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
  startMcpOAuth: (serverId: string) => invoke<ToolsHubSnapshot>("start_mcp_oauth", { serverId }),
  disconnectMcpOAuth: (serverId: string) =>
    invoke<ToolsHubSnapshot>("disconnect_mcp_oauth", { serverId }),
  /** Reads one resource from an enabled, approved MCP server (refused in Tor mode). */
  readMcpResource: (serverId: string, uri: string, revision: string) =>
    invoke<McpResourceReadResult>("read_mcp_resource", { serverId, uri, revision }),
  /** Gets one prompt from an enabled, approved MCP server (refused in Tor mode). */
  getMcpPrompt: (serverId: string, name: string, args: Record<string, string>, revision: string) =>
    invoke<McpPromptGetResult>("get_mcp_prompt", { serverId, name, arguments: args, revision }),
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
  /** `argumentsObj` is the exact object the operator approved (`toolArgsPreview`). */
  executeTool: (toolName: string, argumentsObj: unknown, grant: ToolExecutionGrant) =>
    invoke<ToolExecutionResult>("execute_chat_tool", {
      toolName,
      arguments: argumentsObj,
      requestId: grant.requestId,
      callId: grant.callId,
      approvalGrant: grant.approvalGrant,
      threadId: grant.threadId,
    }),
  resumeMcpToolCall: (continuationId: string, responses: McpResponses) =>
    invoke<ToolExecutionResult>("resume_mcp_tool_call", { continuationId, responses }),
  discardMcpToolCall: (continuationId: string) =>
    invoke<void>("discard_mcp_tool_call", { continuationId }),
};

/** Intermediate results stay out of both the model transcript and local history.
 * Stop discards the continuation locally. The card's Cancel is an MCP response. */
export async function finishMcpToolCall(
  result: ToolExecutionResult,
  signal: AbortSignal,
  ask: (input: McpInputRequired, source: string) => Promise<McpResponses | null>,
  api: Pick<typeof toolsHubApi, "resumeMcpToolCall" | "discardMcpToolCall"> = toolsHubApi,
): Promise<ToolExecutionResult | null> {
  // An expired or already-consumed handle needs no further cleanup.
  const discard = (input: McpInputRequired) =>
    api.discardMcpToolCall(input.continuation_id).catch(() => {});
  let rounds = 0;
  while (result.input_required) {
    const input = result.input_required;
    let responses: McpResponses | null = null;
    try {
      if (signal.aborted) return null;
      if (++rounds > 3 || input.round_trip_count !== rounds) {
        throw new Error("Invalid MCP input round.");
      }
      responses = input.forms.length || input.requests_roots
        ? await ask(input, result.source)
        : { forms: {}, share_roots: false };
      if (!responses || signal.aborted) return null;
    } finally {
      // Includes late input_required results arriving after the turn stopped.
      if (!responses || signal.aborted) await discard(input);
    }

    // IPC cannot retract an already dispatched call. Let the chat finish
    // immediately on Stop, and dispose of any subsequent handle out of band.
    let stop!: () => void;
    const stopped = new Promise<null>((resolve) => {
      stop = () => resolve(null);
      signal.addEventListener("abort", stop, { once: true });
    });
    try {
      const reply = api.resumeMcpToolCall(input.continuation_id, responses);
      const next = await Promise.race([reply, stopped]);
      if (!next) {
        void reply.then((late) => {
          if (late.input_required) return discard(late.input_required);
        }, () => {});
        return null;
      }
      result = next;
    } finally {
      signal.removeEventListener("abort", stop);
    }
  }
  return signal.aborted ? null : result;
}

// ---------------------------------------------------------------------------
// Tool approval: the operator approves the complete arguments, and exactly
// those arguments run.

/** How the operator allowed a tool call: this call, this chat, or every chat. */
export type ToolApprovalGrant = "once" | "session" | "always";

/** Which approval a tool call runs under, checked by `execute_chat_tool`. */
export interface ToolExecutionGrant {
  /** The chat request whose reply asked for the call. */
  requestId: string | null;
  /** The model's id for the call. */
  callId: string | null;
  /**
   * The operator's answer on the approval card. Null when no card was shown:
   * the native side then allows only safe tools, saved Always tools and this
   * chat's Allow Chat grants, from its own records.
   */
  approvalGrant: ToolApprovalGrant | null;
  /** The chat thread: Allow Chat grants hold for this thread only. */
  threadId: string | null;
}

/**
 * Control, format, zero-width and bidi characters: invisible or misleading
 * wherever text has to read exactly as it is.
 */
const HIDDEN_CHAR_CLASS = String.raw`\u0000-\u001f\u007f-\u009f\u00ad\u061c\u180e\u200b-\u200f\u2028-\u202e\u2060-\u206f\ufeff\ufff9-\ufffb`;
/** Hidden characters plus Unicode tag characters, which can smuggle invisible text into a prompt. */
const HIDDEN_TEXT_CHARS = new RegExp(String.raw`[${HIDDEN_CHAR_CLASS}]|[\u{e0000}-\u{e007f}]`, "gu");
/** JSON already shows these as `\t`, `\n` and `\r`, and they are common in arguments. */
const PLAIN_WHITESPACE = new Set(["\t", "\n", "\r"]);

/** `ch` as `\uXXXX` escapes, one per UTF-16 unit: valid inside any JSON string. */
function jsonUnicodeEscape(ch: string): string {
  let out = "";
  for (let i = 0; i < ch.length; i++) out += `\\u${ch.charCodeAt(i).toString(16).padStart(4, "0")}`;
  return out;
}

/** Hidden characters in every key and string of `value`, tabs and line breaks aside. */
function countHiddenChars(value: unknown): number {
  if (typeof value === "string") {
    return (value.match(HIDDEN_TEXT_CHARS) ?? []).filter((ch) => !PLAIN_WHITESPACE.has(ch)).length;
  }
  if (Array.isArray(value)) {
    return value.reduce((sum: number, item: unknown) => sum + countHiddenChars(item), 0);
  }
  if (value && typeof value === "object") {
    return Object.entries(value).reduce(
      (sum: number, [key, item]) => sum + countHiddenChars(key) + countHiddenChars(item),
      0,
    );
  }
  return 0;
}

/** A tool call's complete arguments as indented JSON: every key, item, null and empty string. */
export function canonicalToolArgsJson(args: unknown): string {
  return JSON.stringify(args ?? {}, null, 2);
}

export interface ToolArgsPreview {
  /**
   * `canonicalToolArgsJson` with every hidden character written as a `\uXXXX`
   * escape. It is still JSON for the same arguments: the approval card shows
   * this text, and an approved call runs `JSON.parse` of it.
   */
  json: string;
  /** Hidden, control, bidi and tag characters in the arguments' keys and strings. */
  hiddenChars: number;
}

/** `text` with every hidden character shown as a `\uXXXX` code; tabs and line breaks stay. */
export function showHiddenChars(text: string): string {
  return text.replace(HIDDEN_TEXT_CHARS, (ch) => (PLAIN_WHITESPACE.has(ch) ? ch : jsonUnicodeEscape(ch)));
}

export function toolArgsPreview(args: unknown): ToolArgsPreview {
  // Outside strings the JSON holds only spaces and line breaks, so every other
  // match is inside a string, where its `\uXXXX` escape stands for itself.
  return { json: showHiddenChars(canonicalToolArgsJson(args)), hiddenChars: countHiddenChars(args) };
}

/** Browser tools that open pages or run scripts in them (aligned with Rust `is_never_always_allow_tool`). */
const NEVER_ALWAYS_TOOL_NAMES = new Set([
  "navigate",
  "navigate_page",
  "new_page",
  "open_page",
  "open_url",
  "goto",
  "goto_url",
  "tab_new",
  "new_tab",
  "evaluate",
  "evaluate_script",
  "evaluate_js",
]);
const NEVER_ALWAYS_TOOL_FRAGMENTS = ["navigate", "new_page", "evaluate_script"];

/**
 * A browser navigation or page-script tool: allowed for one call or one chat,
 * never for every chat. MCP tools arrive as `mcp__<server>__<tool>`, where a
 * long name is cut, so the tool's spec decides too when there is one.
 */
export function isNeverAlwaysAllowTool(toolName: string, spec?: object | null): boolean {
  if (spec && "never_always" in spec && spec.never_always) return true;
  const name = toolName.toLowerCase().replaceAll("-", "_");
  const parts = name.split("__");
  return (
    parts.some(
      (part) =>
        NEVER_ALWAYS_TOOL_NAMES.has(part) || part.endsWith("_goto") || part.endsWith("_evaluate"),
    ) || NEVER_ALWAYS_TOOL_FRAGMENTS.some((fragment) => name.includes(fragment))
  );
}

/**
 * What `get_tools_hub` sends in place of a saved MCP header or environment
 * secret, so the WebView never holds it. Saved back unchanged, it keeps the
 * secret on disk.
 */
export const REDACTED_SECRET_SENTINEL = "__LUCID_REDACTED_SECRET__";
/** How the MCP server editor shows a saved, hidden secret. */
export const REDACTED_SECRET_PLACEHOLDER = "•••••• Saved (hidden)";

/** A saved header or environment map for the editor: hidden secrets read as the placeholder. */
export function maskRedactedSecrets(values: Record<string, string> | undefined): Record<string, string> {
  return Object.fromEntries(
    Object.entries(values ?? {}).map(([key, value]) => [
      key,
      value === REDACTED_SECRET_SENTINEL ? REDACTED_SECRET_PLACEHOLDER : value,
    ]),
  );
}

/**
 * The header or environment map to save from the editor. A hidden secret left
 * as the placeholder goes back as the sentinel, which keeps it; a new value
 * replaces it, and a removed line removes it. `missing` lists keys that read
 * as the placeholder with no hidden secret behind them (a new or renamed key):
 * they need a real value before saving.
 */
export function restoreRedactedSecrets(
  edited: Record<string, string>,
  saved: Record<string, string> | undefined,
): { values: Record<string, string>; missing: string[] } {
  const values: Record<string, string> = {};
  const missing: string[] = [];
  for (const [key, value] of Object.entries(edited)) {
    if (value !== REDACTED_SECRET_PLACEHOLDER && value !== REDACTED_SECRET_SENTINEL) {
      values[key] = value;
    } else if (saved?.[key] === REDACTED_SECRET_SENTINEL) {
      values[key] = REDACTED_SECRET_SENTINEL;
    } else {
      missing.push(key);
    }
  }
  return { values, missing };
}

// ---------------------------------------------------------------------------
// Tool rollup: compact views of a tool call's arguments and output.

/** One argument or output field as the tool rollup shows it. */
export interface RenderedEntry {
  /** The raw key: unique within its object, so it keys `{#each}` blocks. */
  id: string;
  /** The key for display, underscores as spaces: two keys may display alike. */
  key: string;
  value: string;
}

export interface RenderedToolOutput {
  kind: "kv" | "list" | "text";
  entries?: RenderedEntry[];
  items?: Array<{ title?: string; fields: RenderedEntry[] }>;
  text?: string;
  truncated?: boolean;
  fullText?: string;
}

function renderedEntry(key: string, value: unknown): RenderedEntry {
  return { id: key, key: key.replaceAll("_", " "), value: formatScalar(value) };
}

export function formatScalar(val: unknown): string {
  if (val === null || val === undefined) return "—";
  if (typeof val === "string") return val;
  if (typeof val === "number" || typeof val === "boolean") return String(val);
  if (Array.isArray(val)) {
    if (val.every((v) => v === null || typeof v !== "object")) {
      return val.map(formatScalar).join(", ");
    }
    return `${val.length} items`;
  }
  try {
    return Object.entries(val as Record<string, unknown>)
      .slice(0, 6)
      .map(([k, v]) => `${k}: ${formatScalar(v)}`)
      .join(" · ");
  } catch {
    return String(val);
  }
}

/**
 * A tool call's non-empty arguments for the rollup (the approval card shows
 * them all). Hidden characters show as `\uXXXX`, as on the card, so a
 * bidi-reordered name can't read differently here.
 */
export function formatToolArguments(args: unknown): RenderedEntry[] {
  if (!args || typeof args !== "object" || Array.isArray(args)) {
    return [];
  }
  return Object.entries(args as Record<string, unknown>)
    .filter(([, v]) => v !== undefined && v !== null && v !== "")
    .map(([key, value]) => {
      const entry = renderedEntry(key, value);
      return { ...entry, key: showHiddenChars(entry.key), value: showHiddenChars(entry.value) };
    });
}

export function renderStructuredOutput(raw: string | undefined): RenderedToolOutput | null {
  if (!raw || !raw.trim()) return null;
  const trimmed = raw.trim();

  if (
    (trimmed.startsWith("{") && trimmed.endsWith("}")) ||
    (trimmed.startsWith("[") && trimmed.endsWith("]"))
  ) {
    try {
      const parsed: unknown = JSON.parse(trimmed);
      if (Array.isArray(parsed)) {
        const items = parsed.slice(0, 12).map((item) => {
          if (item && typeof item === "object" && !Array.isArray(item)) {
            const obj = item as Record<string, unknown>;
            const titleRaw = obj.title ?? obj.name ?? obj.label ?? obj.url;
            const title = typeof titleRaw === "string" ? titleRaw : undefined;
            const fields = Object.entries(obj)
              .filter(([k]) => !(title && (k === "title" || k === "name")))
              .slice(0, 6)
              .map(([k, v]) => renderedEntry(k, v));
            return { title, fields };
          }
          return { fields: [renderedEntry("value", item)] };
        });
        return { kind: "list", items, truncated: parsed.length > 12 };
      }
      if (parsed && typeof parsed === "object") {
        const entries = Object.entries(parsed as Record<string, unknown>)
          .slice(0, 18)
          .map(([k, v]) => renderedEntry(k, v));
        return { kind: "kv", entries, truncated: Object.keys(parsed).length > 18 };
      }
    } catch {
      // Fall through to clean text preview.
    }
  }

  const cleaned = trimmed.replace(/\n{3,}/g, "\n\n");
  const maxChars = 420;
  if (cleaned.length > maxChars) {
    return {
      kind: "text",
      text: `${cleaned.slice(0, maxChars).trimEnd()}…`,
      fullText: cleaned,
      truncated: true,
    };
  }
  return { kind: "text", text: cleaned, fullText: cleaned, truncated: false };
}

// ---------------------------------------------------------------------------
// Capability mesh: image, speech, transcription, translation, OCR, 3D, video
// and music sub-jobs that a private chat can route to this device, the
// Trusted Circle, or (only after explicit per-call approval) the Public Pool.

/** Who ran a capability. Exact match only; anything else is refused. */
export type CapabilityRoute = "local" | "trusted-circle" | "public-pool";
/** What was verified about a capability result. */
export type CapabilityVerification = "local" | "receipt-verified" | "canary-qualified";
/** Where a provider lives: lucidd itself, a local bridged studio, or a peer. */
export type CapabilitySource = "native" | "bridge" | "peer";

const CAPABILITY_ROUTES: readonly CapabilityRoute[] = ["local", "trusted-circle", "public-pool"];
const CAPABILITY_VERIFICATIONS: readonly CapabilityVerification[] = [
  "local",
  "receipt-verified",
  "canary-qualified",
];
const CAPABILITY_SOURCES: readonly CapabilitySource[] = ["native", "bridge", "peer"];
/** How far a provider declared its capability may be shared. */
export type CapabilityShareScope = "local_only" | "trusted_circle" | "public_pool";
const CAPABILITY_SHARE_SCOPES: readonly CapabilityShareScope[] = ["local_only", "trusted_circle", "public_pool"];

/**
 * Types lucidd can route today (`phase-protocol` `known_mime`). Desktop
 * renders more (SVG in a sandboxed frame, WebP, MP3, ...), but only these
 * are offered as tools, sent as inputs or accepted as results.
 */
export const ROUTABLE_INPUT_MIMES: readonly string[] = [
  "image/png",
  "image/jpeg",
  "audio/wav",
  "audio/x-wav",
  "application/pdf",
];
export const ROUTABLE_OUTPUT_MIMES: readonly string[] = [
  "image/png",
  "image/jpeg",
  "audio/wav",
  "audio/x-wav",
  "video/mp4",
  "model/gltf-binary",
  "text/plain",
  "text/markdown",
  "application/json",
];
/** `phase-protocol` caps: 25 MiB of input, 64 MiB of output. */
export const MAX_CAPABILITY_INPUT_BYTES = 25 * 1024 * 1024;
export const MAX_CAPABILITY_OUTPUT_BYTES = 64 * 1024 * 1024;

export function isRoutableOutputMime(mime: unknown): mime is string {
  return typeof mime === "string" && ROUTABLE_OUTPUT_MIMES.includes(mime) && artifactKind(mime) !== null;
}

export interface CapabilityEntry {
  capability_id: string;
  model_id: string;
  display_name: string;
  input_mimes: string[];
  output_mime: string;
  max_input_bytes: number;
  max_output_bytes: number;
  estimated_memory_mib: number;
  public_share_eligible: boolean;
  share_scope: CapabilityShareScope;
  route: CapabilityRoute;
  provider_name: string;
  source: CapabilitySource;
}

/** The provider's declared scope must allow the route it was reached by. */
function scopeAllowsRoute(scope: CapabilityShareScope, route: CapabilityRoute, publicEligible: boolean): boolean {
  switch (route) {
    case "local":
      return true;
    case "trusted-circle":
      return scope !== "local_only";
    case "public-pool":
      return scope === "public_pool" && publicEligible;
  }
}

export interface BridgedProvider {
  provider_id: string;
  provider_name: string;
  capability_count: number;
  last_heartbeat_ms: number;
}

export interface CapabilityCatalog {
  capabilities: CapabilityEntry[];
  bridged_providers: BridgedProvider[];
}

export const EMPTY_CAPABILITY_CATALOG: CapabilityCatalog = Object.freeze({
  capabilities: [],
  bridged_providers: [],
}) as CapabilityCatalog;

/** A verified artifact (digest, type and magic bytes checked natively). */
export interface CapabilityArtifact {
  capability_id: string;
  model_id: string;
  output_mime: string;
  output_text?: string;
  output_base64?: string;
  artifact_sha256: string;
  byte_len: number;
  route: CapabilityRoute;
  verification: CapabilityVerification;
  provider_name: string;
  latency_ms: number;
}

export type CapabilityInvokeOutcome =
  | { status: "ok"; artifact: CapabilityArtifact }
  | {
      status: "public_approval_required";
      capability_id: string;
      provider_count: number;
      public_fallback_available: true;
    };

export interface CapabilityInvokeRequest {
  capability_id: string;
  model_id?: string | null;
  params: Record<string, unknown>;
  input_mime?: string | null;
  input_base64?: string | null;
  /** Set only after the user clicked Allow on the Public Pool approval card. */
  allow_public_pool?: boolean;
  /** Local Only chat: nothing may leave this device. */
  local_only?: boolean;
}

const CAPABILITY_ID = /^[a-z][a-z0-9_]*(\.[a-z][a-z0-9_]*)+$/;
const SHA256_HEX = /^[0-9a-f]{64}$/;
const isRecord = (value: unknown): value is Record<string, unknown> =>
  !!value && typeof value === "object" && !Array.isArray(value);
const boundedString = (value: unknown, max: number): value is string =>
  typeof value === "string" && value.length > 0 && value.length <= max && !/[\u0000-\u001f\u007f​-‏‪-‮⁦-⁩﻿]/.test(value);
const nonNegativeInt = (value: unknown): value is number =>
  typeof value === "number" && Number.isSafeInteger(value) && value >= 0;

export function isCapabilityId(value: unknown): value is string {
  return typeof value === "string" && value.length <= 64 && CAPABILITY_ID.test(value);
}

/** Catalog from the native layer, re-checked: invalid entries are dropped. */
export function normalizeCapabilityCatalog(raw: unknown): CapabilityCatalog {
  if (!isRecord(raw)) return EMPTY_CAPABILITY_CATALOG;
  const capabilities: CapabilityEntry[] = [];
  for (const item of Array.isArray(raw.capabilities) ? raw.capabilities.slice(0, 256) : []) {
    if (!isRecord(item)) continue;
    const route = allowlisted(item.route, CAPABILITY_ROUTES);
    const source = allowlisted(item.source, CAPABILITY_SOURCES);
    const shareScope = allowlisted(item.share_scope, CAPABILITY_SHARE_SCOPES);
    if (
      !route ||
      !source ||
      !shareScope ||
      !isCapabilityId(item.capability_id) ||
      !boundedString(item.model_id, 192) ||
      !boundedString(item.display_name, 80) ||
      !boundedString(item.provider_name, 80) ||
      !isRoutableOutputMime(item.output_mime) ||
      !Array.isArray(item.input_mimes) ||
      item.input_mimes.length > 8 ||
      !item.input_mimes.every((mime) => boundedString(mime, 64)) ||
      !nonNegativeInt(item.max_input_bytes) ||
      item.max_input_bytes > MAX_CAPABILITY_INPUT_BYTES ||
      !nonNegativeInt(item.max_output_bytes) ||
      item.max_output_bytes === 0 ||
      item.max_output_bytes > MAX_CAPABILITY_OUTPUT_BYTES ||
      !nonNegativeInt(item.estimated_memory_mib) ||
      typeof item.public_share_eligible !== "boolean" ||
      (source === "peer" && route === "local") ||
      (shareScope === "public_pool" && !item.public_share_eligible) ||
      !scopeAllowsRoute(shareScope, route, item.public_share_eligible)
    ) {
      continue;
    }
    capabilities.push({
      capability_id: item.capability_id,
      model_id: item.model_id,
      display_name: item.display_name,
      // Types lucidd can't route are dropped; the rest of the entry stays usable.
      input_mimes: (item.input_mimes as string[]).filter((mime) => ROUTABLE_INPUT_MIMES.includes(mime)),
      output_mime: item.output_mime,
      max_input_bytes: item.max_input_bytes,
      max_output_bytes: item.max_output_bytes,
      estimated_memory_mib: item.estimated_memory_mib,
      public_share_eligible: item.public_share_eligible,
      share_scope: shareScope,
      route,
      provider_name: item.provider_name,
      source,
    });
  }
  const bridged_providers: BridgedProvider[] = [];
  for (const item of Array.isArray(raw.bridged_providers) ? raw.bridged_providers.slice(0, 32) : []) {
    if (
      !isRecord(item) ||
      !boundedString(item.provider_id, 128) ||
      !boundedString(item.provider_name, 80) ||
      !nonNegativeInt(item.capability_count) ||
      !nonNegativeInt(item.last_heartbeat_ms)
    ) {
      continue;
    }
    bridged_providers.push({
      provider_id: item.provider_id,
      provider_name: item.provider_name,
      capability_count: item.capability_count,
      last_heartbeat_ms: item.last_heartbeat_ms,
    });
  }
  return { capabilities, bridged_providers };
}

/** Verification never claims more than the route could earn. */
export function capabilityVerificationEarned(
  route: CapabilityRoute,
  verification: CapabilityVerification,
): boolean {
  switch (verification) {
    case "local":
      return route === "local";
    case "receipt-verified":
      return route === "trusted-circle" || route === "public-pool";
    case "canary-qualified":
      return route === "public-pool";
  }
}

/**
 * The native result, re-checked against the request it answers. A private
 * request never accepts a Public Pool artifact, and Local Only accepts
 * nothing from another device.
 */
export function normalizeInvokeOutcome(
  raw: unknown,
  request: CapabilityInvokeRequest,
): CapabilityInvokeOutcome {
  if (!isRecord(raw)) throw new Error("LUCID returned an invalid capability result.");
  if (raw.status === "public_approval_required") {
    if (raw.capability_id !== request.capability_id || raw.public_fallback_available !== true) {
      throw new Error("LUCID returned an invalid capability result.");
    }
    if (request.allow_public_pool || request.local_only) {
      throw new Error("No provider could run this capability.");
    }
    return {
      status: "public_approval_required",
      capability_id: request.capability_id,
      provider_count: nonNegativeInt(raw.provider_count) ? raw.provider_count : 0,
      public_fallback_available: true,
    };
  }
  const artifact = raw.status === "ok" && isRecord(raw.artifact) ? raw.artifact : null;
  if (!artifact) throw new Error("LUCID returned an invalid capability result.");
  const route = allowlisted(artifact.route, CAPABILITY_ROUTES);
  const verification = allowlisted(artifact.verification, CAPABILITY_VERIFICATIONS);
  if (!route || !verification || !capabilityVerificationEarned(route, verification)) {
    throw new Error("Capability result has an unknown route or unearned verification.");
  }
  if (route === "public-pool" && !request.allow_public_pool) {
    throw new Error("LUCID refused a Public Pool capability result for a private chat.");
  }
  if (request.local_only && route !== "local") {
    throw new Error("LUCID refused a capability result from another device in Local Only mode.");
  }
  const kind = isRoutableOutputMime(artifact.output_mime) ? artifactKind(artifact.output_mime) : null;
  const text = artifact.output_text;
  const base64 = artifact.output_base64;
  const payloadOk =
    kind === "text"
      ? typeof text === "string" && text.length > 0 && base64 === undefined
      : kind !== null && isBase64(base64) && text === undefined;
  if (
    artifact.capability_id !== request.capability_id ||
    !boundedString(artifact.model_id, 192) ||
    !boundedString(artifact.provider_name, 80) ||
    typeof artifact.artifact_sha256 !== "string" ||
    !SHA256_HEX.test(artifact.artifact_sha256) ||
    !nonNegativeInt(artifact.byte_len) ||
    !nonNegativeInt(artifact.latency_ms) ||
    !payloadOk
  ) {
    throw new Error("Capability result failed validation.");
  }
  return {
    status: "ok",
    artifact: {
      capability_id: request.capability_id,
      model_id: artifact.model_id,
      output_mime: artifact.output_mime as string,
      ...(kind === "text" ? { output_text: text as string } : { output_base64: base64 as string }),
      artifact_sha256: artifact.artifact_sha256,
      byte_len: artifact.byte_len,
      route,
      verification,
      provider_name: artifact.provider_name,
      latency_ms: artifact.latency_ms,
    },
  };
}

export function capabilityRouteLabel(route: CapabilityRoute): string {
  switch (route) {
    case "local":
      return "Local";
    case "trusted-circle":
      return "Trusted Circle";
    case "public-pool":
      return "Public Pool · Pseudonymous";
  }
}

export function capabilityVerificationLabel(verification: CapabilityVerification): string {
  switch (verification) {
    case "local":
      return "Local";
    case "receipt-verified":
      return "Receipt Verified";
    case "canary-qualified":
      return "Canary Qualified";
  }
}

const CAPABILITY_NAMES: Record<string, string> = {
  "image.generate": "image generation",
  "image.edit": "image editing",
  "image.describe": "image description",
  "text.translate": "translation",
  "audio.speak": "speech",
  "audio.transcribe": "transcription",
  "document.ocr": "OCR",
  "mesh3d.generate": "3D model",
  "video.generate": "video",
  "music.generate": "music",
};

export function capabilityLabel(capabilityId: string): string {
  return CAPABILITY_NAMES[capabilityId] ?? capabilityId;
}

/** The question on the inline Public Pool approval card. */
export function publicSpilloverPrompt(capabilityId: string): string {
  return `No local ${capabilityLabel(capabilityId)} provider found — run on Public Pool (Pseudonymous)?`;
}

/** An attachment or earlier artifact in this chat that a tool may read. */
export interface CapabilityInputRef {
  ref: string;
  label: string;
  mime: string;
  base64: string;
}

// ---------------------------------------------------------------------------
// Audio and PDF attachments: files a chat holds for capability tools
// (transcription, OCR). The model sees only a text manifest (ref, name, type,
// size); the bytes go to a capability, never into a prompt.

export type ChatFileKind = "audio" | "pdf";

/** Types a user may attach for capability tools, matching `capabilities.rs`. */
export const CHAT_FILE_MIMES: readonly string[] = ["audio/wav", "audio/x-wav", "application/pdf"];
/** The `phase-protocol` input cap, which `capabilities.rs` enforces again. */
export const MAX_CHAT_FILE_BYTES = MAX_CAPABILITY_INPUT_BYTES;
export const MAX_PENDING_FILES = 4;
export const MAX_ATTACHMENT_NAME_CHARS = 64;
/**
 * Most audio and PDF bytes one chat holds in memory, sent and pending
 * together. Compaction and reopening a thread release them.
 */
export const MAX_HELD_CHAT_FILE_BYTES = 64 * 1024 * 1024;
/** Highest ref number (`pdf-9999`): what `isChatFileRef` and `chat_store.rs` accept. */
export const MAX_CHAT_FILE_REF = 9999;

/** An audio or PDF file attached to a user message. */
export interface ChatFileAttachment {
  /** How tools and the manifest refer to it, e.g. `audio-1` or `pdf-2`. */
  ref: string;
  /** Sanitized display name. */
  name: string;
  mime: string;
  byte_len: number;
  /** In memory for this session only: never persisted, never in a prompt. */
  base64?: string;
}

export function chatFileKind(mime: unknown): ChatFileKind | null {
  if (mime === "audio/wav" || mime === "audio/x-wav") return "audio";
  return mime === "application/pdf" ? "pdf" : null;
}

const FILE_REF = /^(audio|pdf)-([1-9][0-9]{0,3})$/;

/** A stored ref is used only when it is well formed and matches its type. */
export function isChatFileRef(ref: unknown, mime: unknown): ref is string {
  const match = typeof ref === "string" ? FILE_REF.exec(ref) : null;
  return !!match && match[1] === chatFileKind(mime);
}

/** Supported attachment type from the declared type, else the extension. */
export function chatFileMime(name: string, declaredType: string): string | null {
  const type = (declaredType || "").toLowerCase().trim();
  if (type === "application/pdf") return "application/pdf";
  if (type === "audio/x-wav") return "audio/x-wav";
  if (type === "audio/wav" || type === "audio/wave" || type === "audio/vnd.wave") return "audio/wav";
  if (type && type !== "application/octet-stream") return null;
  const ext = (name || "").toLowerCase().split(".").pop() ?? "";
  if (ext === "pdf") return "application/pdf";
  if (ext === "wav" || ext === "wave") return "audio/wav";
  return null;
}

// Hidden characters, plus the characters the manifest uses as delimiters,
// never reach the UI or a prompt.
const UNSAFE_NAME_CHARS = new RegExp(String.raw`[${HIDDEN_CHAR_CLASS}"` + "`" + String.raw`<>[\]{}\\/]`, "g");

/** A bounded, single-line display name; keeps the extension when shortened. */
export function sanitizeAttachmentName(raw: unknown, fallback = "attachment"): string {
  const base = typeof raw === "string" ? (raw.split(/[\\/]/).pop() ?? "") : "";
  // Line breaks and tabs read as spaces; hidden and delimiter characters go.
  const cleaned = base.replace(/\s+/g, " ").replace(UNSAFE_NAME_CHARS, "").replace(/ {2,}/g, " ").trim();
  if (!cleaned) return fallback;
  const chars = Array.from(cleaned);
  if (chars.length <= MAX_ATTACHMENT_NAME_CHARS) return cleaned;
  const dot = cleaned.lastIndexOf(".");
  const ext = dot > 0 && cleaned.length - dot <= 8 ? Array.from(cleaned.slice(dot)) : [];
  return `${chars.slice(0, MAX_ATTACHMENT_NAME_CHARS - ext.length - 1).join("")}…${ext.join("")}`;
}

export interface ChatFileMeta {
  name: string;
  type: string;
  size: number;
}

const kindNoun = (mime: string) => (chatFileKind(mime) === "pdf" ? "PDF document" : "WAV file");
const MIB = 1024 * 1024;

/** Checks before a file is read: a supported type, not empty, within the cap. */
export function chatFileProblem(file: ChatFileMeta): string | null {
  const name = sanitizeAttachmentName(file.name);
  const mime = chatFileMime(file.name, file.type);
  if (!mime) return `“${name}” isn't a WAV audio file or PDF document.`;
  if (!Number.isSafeInteger(file.size) || file.size <= 0) return `“${name}” is empty.`;
  if (file.size > MAX_CHAT_FILE_BYTES) {
    return `“${name}” is ${(file.size / MIB).toFixed(1)} MiB. Audio and PDF attachments are limited to ${MAX_CHAT_FILE_BYTES / MIB} MiB.`;
  }
  return null;
}

export type ChatFileCheck =
  | { ok: true; name: string; mime: string; kind: ChatFileKind; byte_len: number }
  | { ok: false; error: string };

/** The full check on the bytes read: type, size cap and exact magic bytes. */
export function validateChatFile(file: ChatFileMeta, bytes: Uint8Array): ChatFileCheck {
  // Named fields, not a spread: a DOM `File` keeps name and type on its prototype.
  const problem = chatFileProblem({ name: file.name, type: file.type, size: bytes.length });
  if (problem) return { ok: false, error: problem };
  const name = sanitizeAttachmentName(file.name);
  const mime = chatFileMime(file.name, file.type)!;
  if (!bytesMatchMime(mime, bytes)) {
    return { ok: false, error: `“${name}” isn't a valid ${kindNoun(mime)}.` };
  }
  return { ok: true, name, mime, kind: chatFileKind(mime)!, byte_len: bytes.length };
}

/**
 * Why audio and PDF files can't be attached right now, or null. Tor mode
 * fails closed (no mesh), and a Public Pool chat offers no mesh tools and
 * must not receive file names.
 */
export function chatFileAttachmentBlocked(state: { torLocked: boolean; publicPoolChat: boolean }): string | null {
  if (state.torLocked) return "Audio and PDF attachments are unavailable in Tor mode.";
  if (state.publicPoolChat) {
    return "Audio and PDF attachments need a private model: Public Pool chats can't use LUCID Mesh tools.";
  }
  return null;
}

/** Audio and PDF bytes a chat holds in memory: sent files that still have them, plus the composer's. */
export function heldChatFileBytes(
  messages: readonly { files?: readonly ChatFileAttachment[] }[],
  pending: readonly { byte_len: number; base64?: string }[] = [],
): number {
  const sent = messages.flatMap((message) => message.files ?? []);
  return [...sent, ...pending].reduce((sum, file) => sum + (file.base64 !== undefined ? file.byte_len : 0), 0);
}

/** Why `file` would take the chat past its in-memory attachment budget, or null. */
export function chatFileBudgetProblem(file: ChatFileMeta, heldBytes: number): string | null {
  const total = heldBytes + file.size;
  if (total <= MAX_HELD_CHAT_FILE_BYTES) return null;
  return `“${sanitizeAttachmentName(file.name)}” would bring this chat's audio and PDF files to ${(total / MIB).toFixed(1)} MiB; a chat holds at most ${MAX_HELD_CHAT_FILE_BYTES / MIB} MiB of them. Remove a file, compact earlier turns, or start a new chat.`;
}

/** True once any message in the chat carries audio or PDF attachments, sent or reopened. */
export function chatHasFileAttachments(messages: readonly { files?: readonly unknown[] }[]): boolean {
  return messages.some((message) => (message.files?.length ?? 0) > 0);
}

/**
 * Why this chat can't send to, or be compacted by, a Public Pool model, or
 * null. A chat with audio or PDF attachments stays private: even their names
 * never reach a volunteer provider.
 */
export function publicPoolChatBlocked(state: {
  publicPoolChat: boolean;
  messages: readonly { files?: readonly unknown[] }[];
}): string | null {
  if (!state.publicPoolChat || !chatHasFileAttachments(state.messages)) return null;
  return "This chat has audio or PDF attachments, so it stays private. Choose a private model, or start a new chat to use the Public Pool.";
}

/** Why a message's files can't be sent again by Regenerate, or null. */
export function regenerateAttachmentProblem(files: readonly ChatFileAttachment[] | undefined): string | null {
  if (!(files ?? []).some((file) => file.base64 === undefined)) return null;
  return "This message's audio and PDF files aren't kept once a chat is closed, so it can't be regenerated. Attach the files again in a new message.";
}

/** Why `/image` can't send with what the composer holds, or null. */
export function imageCommandAttachmentProblem(pending: { images: number; files: number }): string | null {
  if (pending.images > 0) return "Use the dedicated PNG reference picker to edit an image.";
  if (pending.files > 0) return "Remove the audio and PDF files to use /image: it doesn't read them.";
  return null;
}

/** What `AttachmentIntake` needs from the composer it fills. */
export interface AttachmentIntakeHost<F, T> {
  /** Most items one message holds. */
  limit: number;
  /** Items already waiting in the composer. */
  pendingCount(): number;
  /** Why nothing can be attached now, or null. Asked again after every read. */
  blocked(): string | null;
  /** Reads and checks one file; throws an Error whose message the user sees. */
  read(file: F): Promise<T>;
  /** Puts one checked file in the composer. */
  accept(item: T): void;
  /** Shown when the composer is already full. */
  fullMessage: string;
  /** Shown when only the first `count` files of a drop fit. */
  partialMessage(count: number): string;
  /** A byte budget across the chat; reads still in flight count against it. */
  budget?: {
    size(file: F): number;
    held(): number;
    problem(file: F, heldBytes: number): string | null;
  };
}

/**
 * Attaches dropped, pasted or picked files to the composer. Each read holds
 * its slot (and its bytes) while it runs, so concurrent drops can't overfill
 * a message or the budget, and a read that finishes after a thread switch,
 * or after the chat stopped taking files, is discarded rather than landing
 * in the wrong chat.
 */
export class AttachmentIntake {
  #generation = 0;
  #reading = 0;
  #reservedBytes = 0;
  readonly #onChange: (() => void) | undefined;

  /** `onChange` runs whenever `inFlight` changes. */
  constructor(onChange?: () => void) {
    this.#onChange = onChange;
  }

  /** Files being read right now. */
  get inFlight(): number {
    return this.#reading;
  }

  /** A thread switch, new chat or teardown: reads still running are discarded. */
  reset(): void {
    this.#generation += 1;
  }

  #release(slots: number): void {
    if (slots <= 0) return;
    this.#reading -= slots;
    this.#onChange?.();
  }

  /** Attaches what fits; returns the message to show, or null. */
  async attach<F, T>(files: readonly F[], host: AttachmentIntakeHost<F, T>): Promise<string | null> {
    if (files.length === 0) return null;
    const blocked = host.blocked();
    if (blocked) return blocked;
    const free = host.limit - host.pendingCount() - this.#reading;
    if (free <= 0) return host.fullMessage;
    const batch = files.slice(0, free);
    const generation = this.#generation;
    let slots = batch.length;
    this.#reading += slots;
    this.#onChange?.();
    let message: string | null = null;
    try {
      for (const file of batch) {
        if (generation !== this.#generation) return null;
        const budget = host.budget;
        const size = budget?.size(file) ?? 0;
        const overBudget = budget ? budget.problem(file, budget.held() + this.#reservedBytes) : null;
        if (overBudget) {
          message = overBudget;
          slots -= 1;
          this.#release(1);
          continue;
        }
        this.#reservedBytes += size;
        let read: { item: T } | { error: string };
        try {
          read = { item: await host.read(file) };
        } catch (err) {
          read = { error: err instanceof Error ? err.message : String(err) };
        }
        // Released in the same step the file lands, so nothing double-counts it.
        this.#reservedBytes -= size;
        slots -= 1;
        this.#release(1);
        if (generation !== this.#generation) return null;
        if ("error" in read) {
          message = read.error;
          continue;
        }
        const nowBlocked = host.blocked();
        if (nowBlocked) return nowBlocked;
        host.accept(read.item);
      }
    } finally {
      this.#release(slots);
    }
    if (message) return message;
    return files.length > free ? host.partialMessage(free) : null;
  }
}

/** The chat messages capability inputs are collected from. */
export interface CapabilityInputMessage {
  role: string;
  /** False for a turn that was stopped or failed (or is still running). */
  inHistory?: boolean;
  images?: readonly string[];
  files?: readonly ChatFileAttachment[];
  capabilityArtifacts?: readonly { artifact: CapabilityArtifact; ref: string }[];
}

/**
 * Refs for files about to be sent: numbering continues after the highest
 * ref of each type already in the chat, so refs never repeat or shift.
 * Throws once a type's numbers run out, rather than minting a ref that every
 * later check (and the history store) would reject.
 */
export function assignChatFileRefs<T extends Omit<ChatFileAttachment, "ref">>(
  messages: readonly CapabilityInputMessage[],
  pending: readonly T[],
): (T & { ref: string })[] {
  const next: Record<ChatFileKind, number> = { audio: 1, pdf: 1 };
  for (const message of messages) {
    for (const file of message.files ?? []) {
      const match = isChatFileRef(file.ref, file.mime) ? FILE_REF.exec(file.ref)! : null;
      if (match) {
        const kind = match[1] as ChatFileKind;
        next[kind] = Math.max(next[kind], Number(match[2]) + 1);
      }
    }
  }
  return pending.flatMap((file) => {
    const kind = chatFileKind(file.mime);
    if (!kind) return [];
    if (next[kind] > MAX_CHAT_FILE_REF) {
      throw new Error(
        `This chat has used every ${kind === "pdf" ? "PDF" : "audio"} file number, up to ${kind}-${MAX_CHAT_FILE_REF}. Start a new chat to attach more.`,
      );
    }
    return [{ ...file, ref: `${kind}-${next[kind]++}` }];
  });
}

/** Why `pending` can't be given refs in this chat, or null. */
export function chatFileRefProblem(
  messages: readonly CapabilityInputMessage[],
  pending: readonly Omit<ChatFileAttachment, "ref">[],
): string | null {
  try {
    assignChatFileRefs(messages, pending);
    return null;
  } catch (err) {
    return err instanceof Error ? err.message : String(err);
  }
}

const DATA_URL_IMAGE = /^data:(image\/(?:png|jpeg));base64,([A-Za-z0-9+/]+={0,2})$/;

/**
 * Attachments and earlier artifacts in this chat a capability may read, in a
 * stable order. Images are numbered by position (`image-1`, ...); audio and
 * PDF files keep the ref they were sent with (`audio-1`, `pdf-1`); `pending`
 * is the turn about to be sent, its files already given refs. A stopped or
 * failed turn never reached the model's history, so it offers nothing;
 * `live` names the turn still running, whose own inputs stay usable.
 */
export function collectCapabilityInputs(
  messages: readonly CapabilityInputMessage[],
  pending: { images?: readonly string[]; files?: readonly ChatFileAttachment[] } = {},
  live: readonly CapabilityInputMessage[] = [],
): CapabilityInputRef[] {
  const inputs: CapabilityInputRef[] = [];
  const seen = new Set<string>();
  let imageCount = 0;
  const addImage = (url: string) => {
    imageCount += 1;
    const match = DATA_URL_IMAGE.exec(url);
    if (match) {
      inputs.push({
        ref: `image-${imageCount}`,
        label: `image ${imageCount} attached by the user`,
        mime: match[1]!,
        base64: match[2]!,
      });
    }
  };
  const addFile = (file: ChatFileAttachment) => {
    // Files restored from history have no bytes; a ref is used once.
    if (!isChatFileRef(file.ref, file.mime) || !isBase64(file.base64) || seen.has(file.ref)) return;
    seen.add(file.ref);
    inputs.push({
      ref: file.ref,
      label: `${chatFileKind(file.mime) === "pdf" ? "PDF document" : "audio file"} ${sanitizeAttachmentName(file.name)} attached by the user`,
      mime: file.mime,
      base64: file.base64,
    });
  };
  for (const message of messages) {
    if (message.inHistory === false && !live.includes(message)) continue;
    if (message.role === "user") {
      for (const url of message.images ?? []) addImage(url);
      for (const file of message.files ?? []) addFile(file);
    }
    for (const item of message.capabilityArtifacts ?? []) {
      if (item.artifact.output_base64) {
        inputs.push({
          ref: item.ref,
          label: `${capabilityLabel(item.artifact.capability_id)} result`,
          mime: item.artifact.output_mime,
          base64: item.artifact.output_base64,
        });
      }
    }
  }
  for (const url of pending.images ?? []) addImage(url);
  for (const file of pending.files ?? []) addFile(file);
  return inputs;
}

/** Metadata only, for the history store: the bytes never leave memory. */
export function storeChatFiles(files: readonly ChatFileAttachment[] | undefined): StoredChatAttachment[] | undefined {
  const stored = (files ?? [])
    .filter((file) => isChatFileRef(file.ref, file.mime))
    .map((file) => ({ ref: file.ref, name: sanitizeAttachmentName(file.name), mime: file.mime, byte_len: file.byte_len }));
  return stored.length > 0 ? stored : undefined;
}

/** Attachment metadata from a stored thread, re-checked. */
export function restoreChatFiles(stored: unknown): ChatFileAttachment[] | undefined {
  if (!Array.isArray(stored)) return undefined;
  const files = stored
    .filter(
      (item): item is StoredChatAttachment =>
        isRecord(item) &&
        isChatFileRef(item.ref, item.mime) &&
        nonNegativeInt(item.byte_len) &&
        item.byte_len > 0 &&
        item.byte_len <= MAX_CHAT_FILE_BYTES,
    )
    .slice(0, MAX_PENDING_FILES * 2)
    .map((item) => ({ ref: item.ref, name: sanitizeAttachmentName(item.name), mime: item.mime, byte_len: item.byte_len }));
  return files.length > 0 ? files : undefined;
}

// ---------------------------------------------------------------------------
// The Mesh indicator: what this chat can reach right now, by route.

export interface MeshCapabilityItem {
  capability_id: string;
  /** Human label, e.g. "Transcription". */
  label: string;
  /** Distinct provider names, display-safe. */
  providers: string[];
}

export interface MeshRouteGroup {
  route: CapabilityRoute;
  /** "Local", "Trusted Circle" or "Public Pool". */
  label: string;
  items: MeshCapabilityItem[];
}

export interface MeshCapabilitySummary {
  /** Distinct capabilities this chat can use, across every route. */
  count: number;
  groups: MeshRouteGroup[];
  /** Capabilities on other devices that Local Only keeps out of this chat. */
  hiddenByLocalOnly: number;
  /** A Public Pool chat: Mesh tools are off, so nothing is usable. */
  paused: boolean;
}

const ROUTE_GROUP_LABELS: Record<CapabilityRoute, string> = {
  local: "Local",
  "trusted-circle": "Trusted Circle",
  "public-pool": "Public Pool",
};

/** Provider label by route: another device's own name is never shown. */
const ROUTE_PROVIDER_LABELS: Record<CapabilityRoute, string> = {
  local: "This device",
  "trusted-circle": "Trusted Circle peer",
  "public-pool": "Public Pool provider",
};

const LOOKS_LIKE_ADDRESS = [
  // libp2p PeerIds (Ed25519 `12D3KooW…`, RSA `Qm…`) and any long base58 token.
  /\b(?:12D3KooW|Qm)[1-9A-HJ-NP-Za-km-z]{8,}/,
  /[1-9A-HJ-NP-Za-km-z]{32,}/,
  // Multiaddrs, IPv4 and IPv6.
  /\/(?:ip4|ip6|dns4?|dns6|p2p|tcp|udp|quic)\b/i,
  /\b\d{1,3}(?:\.\d{1,3}){3}\b/,
  /\b(?:[0-9a-f]{1,4}:){2,7}[0-9a-f]{1,4}\b/i,
  /::/,
];

/**
 * The provider as the UI shows it. Only this device's own providers (LUCID,
 * or a bridged studio app) are shown by name, and never a PeerId or address;
 * a Trusted Circle or Public Pool provider is shown by route alone, since its
 * name is whatever that device chose to send.
 */
export function displayProviderName(entry: Pick<CapabilityEntry, "provider_name" | "route">): string {
  if (entry.route !== "local") return ROUTE_PROVIDER_LABELS[entry.route];
  const name = entry.provider_name.trim();
  if (!name || LOOKS_LIKE_ADDRESS.some((pattern) => pattern.test(name))) return ROUTE_PROVIDER_LABELS.local;
  return name;
}

/** Capability label for a heading or list row, e.g. "Transcription". */
export function capabilityTitle(capabilityId: string): string {
  const label = capabilityLabel(capabilityId);
  return label === capabilityId ? label : label.charAt(0).toUpperCase() + label.slice(1);
}

/**
 * Live capabilities grouped by route, most private first: what the chat's
 * Mesh pill shows. Uses the same rules as the tools themselves: a chat tool
 * exists for it (`generate_image` only when the chat may generate images),
 * routable output, Local Only keeps only this device, and a Public Pool chat
 * uses none.
 */
export function summarizeMeshCapabilities(
  catalog: CapabilityCatalog,
  options: { localOnly: boolean; publicPoolChat?: boolean; imageTool?: boolean },
): MeshCapabilitySummary {
  if (options.publicPoolChat) return { count: 0, groups: [], hiddenByLocalOnly: 0, paused: true };
  const toolIds = new Set(CAPABILITY_TOOLS.map((tool) => tool.capabilityId));
  if (options.imageTool !== false) toolIds.add(capabilityIdForTool(IMAGE_TOOL_NAME)!);
  const usable = catalog.capabilities.filter(
    (entry) => toolIds.has(entry.capability_id) && isRoutableOutputMime(entry.output_mime),
  );
  const shown = usable.filter((entry) => !options.localOnly || entry.route === "local");
  const groups: MeshRouteGroup[] = [];
  for (const route of CAPABILITY_ROUTES) {
    const items = new Map<string, MeshCapabilityItem>();
    for (const entry of shown) {
      if (entry.route !== route) continue;
      const item = items.get(entry.capability_id) ?? {
        capability_id: entry.capability_id,
        label: capabilityTitle(entry.capability_id),
        providers: [],
      };
      const provider = displayProviderName(entry);
      if (!item.providers.includes(provider) && item.providers.length < 4) item.providers.push(provider);
      items.set(entry.capability_id, item);
    }
    if (items.size > 0) {
      groups.push({
        route,
        label: ROUTE_GROUP_LABELS[route],
        items: [...items.values()].sort((a, b) => a.label.localeCompare(b.label)),
      });
    }
  }
  const ids = (entries: CapabilityEntry[]) => new Set(entries.map((entry) => entry.capability_id));
  const shownIds = ids(shown);
  return {
    count: shownIds.size,
    groups,
    hiddenByLocalOnly: [...ids(usable)].filter((id) => !shownIds.has(id)).length,
    paused: false,
  };
}

/**
 * `phase-protocol` remote parameter rules: free text (prompt, text, style,
 * lyrics) is at most 16 KiB of UTF-8 without NUL; names (voice, language,
 * src, dst) are ASCII letters, digits, `_`, `.` and `-`, never `.` or `..`.
 */
export const MAX_CAPABILITY_TEXT_BYTES = 16 * 1024;
const IDENTIFIER_ARG = /^[A-Za-z0-9][A-Za-z0-9_.-]{0,39}$/;
const utf8Length = (value: string) => new TextEncoder().encode(value).length;

type ArgSpec =
  | { type: "string"; max: number; description: string; required?: boolean; identifier?: boolean }
  | { type: "integer"; min: number; max: number; description: string; required?: boolean };

interface CapabilityToolSpec {
  name: string;
  capabilityId: string;
  displayName: string;
  description: string;
  args: Record<string, ArgSpec>;
  /** Accepts one input from the chat, chosen from these types. */
  inputMimes?: readonly string[];
  /** Maps validated tool arguments to the capability's `params`. */
  params: (args: Record<string, string | number>) => Record<string, unknown>;
}

const pick = (args: Record<string, string | number>, map: Record<string, string>) =>
  Object.fromEntries(
    Object.entries(map)
      .filter(([arg]) => args[arg] !== undefined)
      .map(([arg, param]) => [param, args[arg]]),
  );

/** Image generation keeps its existing `generate_image` tool name. */
export const IMAGE_TOOL_NAME = "generate_image";

const CAPABILITY_TOOLS: readonly CapabilityToolSpec[] = [
  {
    name: "mesh_translate",
    capabilityId: "text.translate",
    displayName: "Translate",
    description: "Translate text with a dedicated translation model on this device or the user's Trusted Circle. Returns the translated text.",
    args: {
      text: { type: "string", max: 16_000, description: "Text to translate", required: true },
      target_language: { type: "string", max: 40, identifier: true, description: "Target language code, e.g. en, es or pt-BR", required: true },
      source_language: { type: "string", max: 40, identifier: true, description: "Source language code, if known" },
    },
    params: (args) => pick(args, { text: "text", source_language: "src", target_language: "dst" }),
  },
  {
    name: "mesh_speak",
    capabilityId: "audio.speak",
    displayName: "Speak",
    description: "Synthesize speech from text. The audio clip is shown to the user inline with a player.",
    args: {
      text: { type: "string", max: 4_000, description: "Text to speak", required: true },
      voice: { type: "string", max: 40, identifier: true, description: "Optional voice ID, e.g. en_US-lessac" },
    },
    params: (args) => pick(args, { text: "text", voice: "voice" }),
  },
  {
    name: "mesh_transcribe",
    capabilityId: "audio.transcribe",
    displayName: "Transcribe",
    description: "Transcribe an audio clip from this chat to text.",
    args: {
      language: { type: "string", max: 40, identifier: true, description: "Spoken language code, if known, e.g. en" },
    },
    inputMimes: ["audio/wav", "audio/x-wav"],
    params: (args) => pick(args, { language: "language" }),
  },
  {
    name: "mesh_ocr",
    capabilityId: "document.ocr",
    displayName: "Read document (OCR)",
    description: "Extract the text of an image or document attached to this chat as Markdown.",
    args: {},
    inputMimes: ["image/png", "image/jpeg", "application/pdf"],
    params: () => ({}),
  },
  {
    name: "mesh_generate_3d",
    capabilityId: "mesh3d.generate",
    displayName: "Generate 3D model",
    description: "Generate a 3D model (.glb). The model is shown to the user inline with a preview and download.",
    args: {
      // Parts go in the prompt: providers accept only `prompt` and `seed`.
      prompt: {
        type: "string",
        max: 4_000,
        description: "Description of the object, including its parts and how they fit together",
        required: true,
      },
    },
    params: (args) => pick(args, { prompt: "prompt" }),
  },
  {
    name: "mesh_generate_music",
    capabilityId: "music.generate",
    displayName: "Generate music",
    description: "Compose a short piece of music. The audio is shown to the user inline with a player.",
    args: {
      style: { type: "string", max: 500, description: "Style, mood and instrumentation", required: true },
      lyrics: { type: "string", max: 4_000, description: "Optional lyrics" },
    },
    params: (args) => pick(args, { style: "style", lyrics: "lyrics" }),
  },
  {
    name: "mesh_generate_video",
    capabilityId: "video.generate",
    displayName: "Generate video",
    description: "Generate a short video clip. It is shown to the user inline with a player.",
    args: {
      prompt: { type: "string", max: 2_000, description: "Description of the clip", required: true },
      duration_seconds: { type: "integer", min: 1, max: 10, description: "Length in seconds (default chosen by the model)" },
    },
    params: (args) => pick(args, { prompt: "prompt", duration_seconds: "duration" }),
  },
];

/** Tool name → capability, including the image tool. */
export function capabilityIdForTool(name: string): string | null {
  if (name === IMAGE_TOOL_NAME) return "image.generate";
  return CAPABILITY_TOOLS.find((tool) => tool.name === name)?.capabilityId ?? null;
}

export function isMeshToolName(name: string): boolean {
  return CAPABILITY_TOOLS.some((tool) => tool.name === name);
}

/** Catalog entries a chat may use: routable output, and local in Local Only. */
export function usableCapabilityEntries(
  catalog: CapabilityCatalog,
  capabilityId: string,
  localOnly: boolean,
): CapabilityEntry[] {
  return catalog.capabilities.filter(
    (entry) =>
      entry.capability_id === capabilityId &&
      isRoutableOutputMime(entry.output_mime) &&
      (!localOnly || entry.route === "local"),
  );
}

/** Decoded size of a Base64 payload, without decoding it. */
export function base64DecodedLength(base64: string): number {
  const padding = base64.endsWith("==") ? 2 : base64.endsWith("=") ? 1 : 0;
  return Math.max(0, Math.floor((base64.length * 3) / 4) - padding);
}

export interface MeshToolSpec {
  name: string;
  display_name: string;
  source: string;
  capability_id: string;
  definition: unknown;
}

export const MESH_TOOL_SOURCE = "LUCID Mesh";

/** Chat inputs some provider accepts: its type, within its declared size limit. */
function inputRefsFor(spec: CapabilityToolSpec, entries: CapabilityEntry[], inputs: CapabilityInputRef[]) {
  if (!spec.inputMimes) return [];
  const accepts = spec.inputMimes;
  return inputs.filter((input) => {
    if (!accepts.includes(input.mime) || !ROUTABLE_INPUT_MIMES.includes(input.mime)) return false;
    const size = base64DecodedLength(input.base64);
    return entries.some((entry) => entry.input_mimes.includes(input.mime) && size <= entry.max_input_bytes);
  });
}

/**
 * Tool definitions for the mesh capabilities this chat can reach right now.
 * A tool that needs an input is offered only when a compatible attachment
 * or earlier artifact exists, and lists exactly those as choices.
 */
export function meshToolDefinitions(
  catalog: CapabilityCatalog,
  options: { localOnly: boolean; inputs: CapabilityInputRef[] },
): MeshToolSpec[] {
  const tools: MeshToolSpec[] = [];
  for (const spec of CAPABILITY_TOOLS) {
    const entries = usableCapabilityEntries(catalog, spec.capabilityId, options.localOnly);
    if (entries.length === 0) continue;
    const properties: Record<string, unknown> = {};
    const required: string[] = [];
    if (spec.inputMimes) {
      const refs = inputRefsFor(spec, entries, options.inputs);
      if (refs.length === 0) continue;
      properties.input = {
        type: "string",
        enum: refs.map((input) => input.ref),
        description: `Which item from this chat to use: ${refs.map((input) => `${input.ref} (${input.label})`).join(", ")}`,
      };
      required.push("input");
    }
    for (const [key, arg] of Object.entries(spec.args)) {
      properties[key] =
        arg.type === "string"
          ? {
              type: "string",
              maxLength: arg.max,
              ...(arg.identifier ? { pattern: IDENTIFIER_ARG.source } : {}),
              description: arg.description,
            }
          : { type: "integer", minimum: arg.min, maximum: arg.max, description: arg.description };
      if (arg.required) required.push(key);
    }
    tools.push({
      name: spec.name,
      display_name: spec.displayName,
      source: MESH_TOOL_SOURCE,
      capability_id: spec.capabilityId,
      definition: {
        type: "function",
        function: {
          name: spec.name,
          description: spec.description,
          parameters: { type: "object", properties, required, additionalProperties: false },
        },
      },
    });
  }
  return tools;
}

export interface ParsedCapabilityCall {
  capability_id: string;
  params: Record<string, unknown>;
  input: CapabilityInputRef | null;
}

/**
 * Strictly validates a mesh tool call's arguments. Throws a model-readable
 * error. With `reach`, the input must also fit a provider in that catalog.
 */
export function parseMeshToolCall(
  name: string,
  rawArgs: unknown,
  inputs: CapabilityInputRef[],
  reach?: { catalog: CapabilityCatalog; localOnly: boolean },
): ParsedCapabilityCall {
  const spec = CAPABILITY_TOOLS.find((tool) => tool.name === name);
  if (!spec) throw new Error(`Unknown capability tool ${name}`);
  const args = rawArgs ?? {};
  if (!isRecord(args)) throw new Error(`${name} arguments must be an object`);
  const allowed = new Set([...Object.keys(spec.args), ...(spec.inputMimes ? ["input"] : [])]);
  const unknown = Object.keys(args).filter((key) => !allowed.has(key));
  if (unknown.length > 0) throw new Error(`${name} does not accept: ${unknown.join(", ")}`);
  const values: Record<string, string | number> = {};
  for (const [key, arg] of Object.entries(spec.args)) {
    const value = args[key];
    if (value === undefined || value === null) {
      if (arg.required) throw new Error(`${name} requires ${key}`);
      continue;
    }
    if (arg.type === "string") {
      if (
        typeof value !== "string" ||
        !value.trim() ||
        value.length > arg.max ||
        value.includes("\u0000") ||
        utf8Length(value.trim()) > MAX_CAPABILITY_TEXT_BYTES
      ) {
        throw new Error(`${name} ${key} must be text of at most ${arg.max} characters`);
      }
      if (arg.identifier && !IDENTIFIER_ARG.test(value.trim())) {
        throw new Error(`${name} ${key} must be a short code of letters, digits, '_', '.' or '-', e.g. en or pt-BR`);
      }
      values[key] = value.trim();
    } else {
      if (typeof value !== "number" || !Number.isSafeInteger(value) || value < arg.min || value > arg.max) {
        throw new Error(`${name} ${key} must be a whole number from ${arg.min} to ${arg.max}`);
      }
      values[key] = value;
    }
  }
  let input: CapabilityInputRef | null = null;
  if (spec.inputMimes) {
    const usable = reach
      ? inputRefsFor(spec, usableCapabilityEntries(reach.catalog, spec.capabilityId, reach.localOnly), inputs)
      : inputs.filter((candidate) => spec.inputMimes!.includes(candidate.mime));
    input = usable.find((candidate) => candidate.ref === args.input) ?? null;
    if (!input) {
      throw new Error(`${name} needs an input from this chat: ${usable.map((i) => i.ref).join(", ") || "none available"}`);
    }
  }
  return { capability_id: spec.capabilityId, params: spec.params(values), input };
}

/** LUMEN limits, which both `generate_image` paths (engine and mesh) share. */
export const IMAGE_PROMPT_MAX_BYTES = 4096;
export const IMAGE_SEED_MAX = 4_294_967_295;

export interface ImageToolArgs {
  prompt: string;
  width?: number;
  height?: number;
  seed?: number;
}

/**
 * Strictly validates `generate_image` arguments against LUMEN: a prompt of
 * 1-4096 UTF-8 bytes, width and height together (multiples of 64 from 64 to
 * 1024) or neither, and a 32-bit seed. Throws a model-readable error.
 */
export function parseImageToolArgs(rawArgs: unknown): ImageToolArgs {
  const usage =
    `${IMAGE_TOOL_NAME} takes a prompt, optional width and height together ` +
    `(multiples of 64 from 64 to 1024) and an optional seed from 0 to ${IMAGE_SEED_MAX}`;
  if (!isRecord(rawArgs) || Object.keys(rawArgs).some((key) => !["prompt", "width", "height", "seed"].includes(key))) {
    throw new Error(usage);
  }
  const prompt = rawArgs.prompt;
  if (
    typeof prompt !== "string" ||
    !prompt.trim() ||
    prompt.includes("\u0000") ||
    utf8Length(prompt) > IMAGE_PROMPT_MAX_BYTES
  ) {
    throw new Error(`${IMAGE_TOOL_NAME} needs a prompt of at most ${IMAGE_PROMPT_MAX_BYTES} bytes`);
  }
  const integer = (key: "width" | "height" | "seed", valid: (n: number) => boolean) => {
    const value = rawArgs[key];
    if (value === undefined || value === null) return undefined;
    if (typeof value !== "number" || !Number.isSafeInteger(value) || !valid(value)) throw new Error(usage);
    return value;
  };
  const dimension = (n: number) => n >= 64 && n <= 1024 && n % 64 === 0;
  const width = integer("width", dimension);
  const height = integer("height", dimension);
  if ((width === undefined) !== (height === undefined)) {
    throw new Error(`${IMAGE_TOOL_NAME} needs width and height together, or neither`);
  }
  const seed = integer("seed", (n) => n >= 0 && n <= IMAGE_SEED_MAX);
  return {
    prompt,
    ...(width !== undefined && height !== undefined ? { width, height } : {}),
    ...(seed !== undefined ? { seed } : {}),
  };
}

/**
 * Where the chat's `generate_image` tool runs. The mesh is preferred when
 * this device or the Trusted Circle advertises `image.generate` (lucidd then
 * ranks local LUMEN, Trusted Circle LUMEN and bridged studios); otherwise a
 * ready local LUMEN model; otherwise a Public Pool provider, which always
 * asks the user first.
 */
export function chooseImageBackend(
  catalog: CapabilityCatalog,
  options: { lumenReady: boolean; localOnly: boolean },
): "mesh" | "lumen" | null {
  const entries = usableCapabilityEntries(catalog, "image.generate", options.localOnly).filter((entry) =>
    artifactKind(entry.output_mime) === "image",
  );
  if (entries.some((entry) => entry.route !== "public-pool")) return "mesh";
  if (options.lumenReady) return "lumen";
  return entries.length > 0 ? "mesh" : null;
}

export type CapabilityRunResult =
  | { status: "ok"; artifact: CapabilityArtifact }
  | { status: "declined"; capability_id: string; provider_count: number };

/**
 * Runs a capability for a private chat. The first request always forbids
 * public fallback. On HTTP 428 the user is asked; only an explicit Allow
 * sends one more request, with `allow_public_pool`, for this call alone.
 */
export async function runCapabilityWithConsent(
  request: CapabilityInvokeRequest,
  askPublicPool: (offer: { capability_id: string; provider_count: number }) => Promise<boolean>,
  invokeOnce: (request: CapabilityInvokeRequest) => Promise<unknown>,
): Promise<CapabilityRunResult> {
  const privateRequest: CapabilityInvokeRequest = { ...request, allow_public_pool: false };
  const first = normalizeInvokeOutcome(await invokeOnce(privateRequest), privateRequest);
  if (first.status === "ok") return first;
  const offer = { capability_id: first.capability_id, provider_count: first.provider_count };
  // Fails closed even if a 428 ever got past the checks above.
  if (request.local_only) throw new Error("No provider on this device can run this capability.");
  if (!(await askPublicPool(offer))) return { status: "declined", ...offer };
  const publicRequest: CapabilityInvokeRequest = { ...request, local_only: false, allow_public_pool: true };
  const second = normalizeInvokeOutcome(await invokeOnce(publicRequest), publicRequest);
  if (second.status !== "ok") throw new Error("The Public Pool could not run this capability.");
  return second;
}

const MAX_TOOL_TEXT = 12_000;

/**
 * Recognizes a standalone leaked ReAct / JSON tool-call envelope that some
 * local models (e.g. Gemma 4 QAT under large tool lists) emit as plain text
 * instead of native structured `tool_calls`:
 *   `{ "action": "<tool>", "action_input": { ... } | "{ ... }" }`
 *   `{ "name": "<tool>", "arguments": { ... } | "{ ... }" }`
 *
 * Strictly allowlisted: triggers ONLY when the entire trimmed round text
 * (optionally wrapped in a single markdown code fence) is one JSON object with
 * those exact keys and a tool name present in `allowedToolNames`.
 */
export function extractLeakedReActToolCall(
  rawText: string,
  allowedToolNames: ReadonlySet<string>,
): ChatToolCall | null {
  if (allowedToolNames.size === 0) return null;
  let trimmed = rawText.trim();
  if (!trimmed) return null;
  const fence = trimmed.match(/^```(?:json)?\s*\n?([\s\S]*?)\n?```$/i);
  if (fence) trimmed = fence[1].trim();
  if (!trimmed.startsWith("{") || !trimmed.endsWith("}")) return null;

  let parsed: unknown;
  try {
    parsed = JSON.parse(trimmed);
  } catch {
    return null;
  }
  if (!isRecord(parsed)) return null;

  const keys = Object.keys(parsed);
  let nameVal: unknown;
  let inputVal: unknown;
  if (keys.length === 2 && keys.includes("action") && keys.includes("action_input")) {
    nameVal = parsed.action;
    inputVal = parsed.action_input;
  } else if (keys.length === 2 && keys.includes("name") && keys.includes("arguments")) {
    nameVal = parsed.name;
    inputVal = parsed.arguments;
  } else {
    return null;
  }

  if (typeof nameVal !== "string" || !allowedToolNames.has(nameVal)) return null;

  let argsObj: Record<string, unknown>;
  if (typeof inputVal === "string") {
    const inner = inputVal.trim();
    if (!inner) {
      argsObj = {};
    } else {
      try {
        const innerParsed = JSON.parse(inner);
        if (!isRecord(innerParsed)) return null;
        argsObj = innerParsed;
      } catch {
        return null;
      }
    }
  } else if (isRecord(inputVal)) {
    argsObj = inputVal;
  } else if (inputVal === null || inputVal === undefined) {
    argsObj = {};
  } else {
    return null;
  }

  return {
    id: `react-${nameVal}`,
    function: {
      name: nameVal,
      arguments: argsObj,
    },
  };
}

export const TOOL_SEARCH_NAME = "tool_search";
/** MCP definitions shorter than this in total are simply sent with every request. */
export const TOOL_SEARCH_MIN_CHARS = 4000;
/** A server with at most this many tools loads as a whole, so one search is enough. */
export const TOOL_SEARCH_GROUP_MAX = 15;
/** Leaves room for the introduction: lucidd refuses a tool description above 4 KiB. */
const TOOL_LIST_MAX_BYTES = 3500;
/** lucidd refuses a request with more tools, or with larger definitions in total. */
export const MAX_REQUEST_TOOLS = 64;
export const MAX_REQUEST_TOOL_BYTES = 64 * 1024;

export interface ToolSearchPlan {
  /** Sent in full with every request. */
  direct: unknown[];
  /** The `tool_search` definition, when some tools are only listed. */
  search: unknown[];
  /** Tools the model knows by name only until it loads them. */
  deferred: ReadonlyMap<string, ActiveToolSpec>;
}

/** The first sentence of a tool's description, at most `maxChars` long. */
function toolSummary(tool: ActiveToolSpec, maxChars: number): string {
  const fn = isRecord(tool.definition) ? tool.definition.function : null;
  const text = isRecord(fn) && typeof fn.description === "string" ? fn.description : "";
  const sentence = text.replace(/\s+/g, " ").trim().split(/[.!?:](?:\s|$)/, 1)[0] ?? "";
  return sentence.length > maxChars ? `${sentence.slice(0, maxChars).trimEnd()}…` : sentence;
}

/**
 * The model reads every tool definition before it can answer, even a "Hi".
 * Large MCP servers are therefore only listed, one line per tool, until the
 * model loads them with `tool_search`; it then calls them by their own names.
 * This is the client-executed tool search of the OpenAI, Anthropic and Google
 * APIs. Their `defer_loading` flag is not used, because local chat templates
 * ignore it and would still print every definition.
 */
export function planToolSearch(tools: readonly ActiveToolSpec[]): ToolSearchPlan {
  const mcp = tools.filter((tool) => tool.name.startsWith("mcp__"));
  const list =
    JSON.stringify(mcp.map((tool) => tool.definition)).length < TOOL_SEARCH_MIN_CHARS
      ? undefined
      : [90, 40, 0]
          .map((maxChars) =>
            mcp
              .map((tool) => {
                const summary = maxChars > 0 ? toolSummary(tool, maxChars) : "";
                return summary ? `- ${tool.name}: ${summary}` : `- ${tool.name}`;
              })
              .join("\n"),
          )
          .find((text) => utf8Length(text) <= TOOL_LIST_MAX_BYTES);
  if (list === undefined) {
    return { direct: tools.map((tool) => tool.definition), search: [], deferred: new Map() };
  }
  const deferred = new Map(mcp.map((tool) => [tool.name, tool]));
  return {
    direct: tools.filter((tool) => !deferred.has(tool.name)).map((tool) => tool.definition),
    search: [
      {
        type: "function",
        function: {
          name: TOOL_SEARCH_NAME,
          description: `Get the instructions for tools listed here, only when the request needs them. Then call them by name. Listed tools:\n${list}`,
          parameters: {
            type: "object",
            properties: {
              names: {
                type: "array",
                items: { type: "string" },
                description: "Exact names from the list; ask for all you expect to need at once",
              },
            },
            required: ["names"],
          },
        },
      },
    ],
    deferred,
  };
}

/** The function name of a tool definition. */
export function toolDefinitionName(definition: unknown): string | null {
  const fn = isRecord(definition) ? definition.function : null;
  return isRecord(fn) && typeof fn.name === "string" ? fn.name : null;
}

/** Whether a request with these definitions, `name` just added, has room for them. */
export type ToolsFit = (definitions: readonly unknown[], name: string) => boolean;

/**
 * Adds the loaded tools after the ones that are always sent, in the order they
 * were loaded, so loading only ever appends. When the request would get too
 * big for lucidd or the context window (`roomFor`), the last names in `load`
 * go in first, and the tools loaded earliest make room for the newest.
 */
export function withLoadedTools(
  definitions: readonly unknown[],
  load: Iterable<string>,
  deferred: ToolSearchPlan["deferred"],
  roomFor: ToolsFit = () => true,
): unknown[] {
  const fixed: unknown[] = [];
  const names = new Set<string>();
  for (const definition of definitions) {
    const name = toolDefinitionName(definition);
    if (name !== null && deferred.has(name)) names.add(name);
    else fixed.push(definition);
  }
  const wanted = [...load].filter((name) => deferred.has(name));
  for (const name of wanted) names.add(name);
  let count = 0;
  let bytes = 0;
  const fits = (definition: unknown) => {
    const size = utf8Length(JSON.stringify(definition));
    if (count >= MAX_REQUEST_TOOLS || bytes + size > MAX_REQUEST_TOOL_BYTES) return false;
    count += 1;
    bytes += size;
    return true;
  };
  const always = fixed.filter(fits);
  const kept = new Set<string>();
  const withKept = (extra?: string) => [
    ...always,
    ...[...names].filter((name) => kept.has(name) || name === extra).map((name) => deferred.get(name)!.definition),
  ];
  for (const name of new Set([...wanted.reverse(), ...[...names].reverse()])) {
    if (roomFor(withKept(name), name) && fits(deferred.get(name)!.definition)) kept.add(name);
  }
  return withKept();
}

/** `fitWireToBudget`, but loaded tools leave the request before it is given up. */
export function fitRequest(
  wire: readonly ChatRequestMessage[],
  tools: unknown[],
  deferred: ToolSearchPlan["deferred"],
  options: FitOptions,
): { fit: FitResult; tools: unknown[] } {
  const fit = fitWireToBudget(wire, { ...options, tools });
  if (fit.fits || deferred.size === 0) return { fit, tools };
  const kept = withLoadedTools(tools, [], deferred, toolRoom(wire, options).fits);
  return { fit: fitWireToBudget(wire, { ...options, tools: kept }), tools: kept };
}

export interface ToolSearchResult {
  /** The tool result for the model. */
  answer: string;
  /** Loaded tools, offered from the next request on. */
  load: string[];
  /** The definitions to send from the next request on. */
  definitions: unknown[];
}

/**
 * Answers a `tool_search` call, or a call to a tool that is listed but was not
 * offered yet (written out as JSON text: lucidd itself refuses a real call to a
 * tool the request did not declare). Returns `null` for every other call.
 * Nothing runs here. The tools asked for only have to fit (`fits`); the rest of
 * their server, and tools loaded before, stay while there is room to spare.
 */
export function answerToolSearch(
  call: ChatToolCall,
  deferred: ToolSearchPlan["deferred"],
  offered: ReadonlySet<string>,
  definitions: readonly unknown[],
  room: { fits: ToolsFit; spare: ToolsFit } = { fits: () => true, spare: () => true },
): ToolSearchResult | null {
  const { name, arguments: args } = call.function;
  let wanted: unknown[];
  if (name === TOOL_SEARCH_NAME && deferred.size > 0) {
    const names = isRecord(args) ? args.names : undefined;
    wanted = Array.isArray(names) ? names : [names];
  } else if (deferred.has(name) && !offered.has(name)) {
    wanted = [name];
  } else {
    return null;
  }
  const asked = new Set<string>();
  const related = new Set<string>();
  for (const item of wanted) {
    const tool = typeof item === "string" ? deferred.get(item.trim()) : undefined;
    if (!tool) continue;
    asked.add(tool.name);
    const server = [...deferred.values()].filter((other) => other.source === tool.source);
    if (server.length <= TOOL_SEARCH_GROUP_MAX) for (const each of server) related.add(each.name);
  }
  // The tools asked for go last, so they stay when not everything fits.
  const wantedNames = [...[...related].filter((each) => !asked.has(each)), ...asked];
  const next = withLoadedTools(definitions, wantedNames, deferred, (tools, each) =>
    (asked.has(each) ? room.fits : room.spare)(tools, each),
  );
  const sent = new Set(next.map(toolDefinitionName));
  const load = wantedNames.filter((each) => sent.has(each));
  const tooLarge = [...asked].filter((each) => !sent.has(each));
  const answer = [
    load.length > 0 ? `Loaded: ${load.join(", ")}. Nothing has run yet: call them now by name.` : "",
    tooLarge.length > 0
      ? `Not loaded, because the context window has no room left for them: ${tooLarge.join(", ")}. Answer without them and tell the user.`
      : "",
  ].filter(Boolean);
  return {
    answer: answer.join(" ") || `No such tool. Listed tools: ${[...deferred.keys()].join(", ")}`,
    load,
    definitions: next,
  };
}

/** What the chat model learns from a finished capability call. */
export function capabilityToolResult(artifact: CapabilityArtifact, ref: string | null): string {
  const provenance = {
    capability: artifact.capability_id,
    model: artifact.model_id,
    route: capabilityRouteLabel(artifact.route),
    verification: capabilityVerificationLabel(artifact.verification),
    provider: displayProviderName(artifact),
    latency_ms: artifact.latency_ms,
  };
  if (artifact.output_text !== undefined) {
    const text = artifact.output_text;
    return JSON.stringify({
      ...provenance,
      text: text.length > MAX_TOOL_TEXT ? `${text.slice(0, MAX_TOOL_TEXT)}…` : text,
      truncated: text.length > MAX_TOOL_TEXT,
    });
  }
  return JSON.stringify({
    ...provenance,
    output_mime: artifact.output_mime,
    bytes: artifact.byte_len,
    sha256: artifact.artifact_sha256,
    artifact: ref,
    shown_to_user: "inline, with its provenance; do not describe its bytes",
  });
}

export const capabilityApi = {
  list: async (): Promise<CapabilityCatalog> =>
    normalizeCapabilityCatalog(await invoke<unknown>("list_capabilities")),
  /** One request. Stopping the chat cancels it natively. */
  invokeOnce: async (request: CapabilityInvokeRequest, signal?: AbortSignal): Promise<unknown> => {
    if (signal?.aborted) throw new Error("Capability request cancelled");
    const requestId = newUuid();
    const cancel = () => {
      void invoke("cancel_capability", { requestId }).catch(() => {});
    };
    signal?.addEventListener("abort", cancel, { once: true });
    try {
      const result = await invoke<unknown>("invoke_capability", {
        requestId,
        request: {
          capability_id: request.capability_id,
          model_id: request.model_id ?? null,
          params: request.params,
          input_mime: request.input_mime ?? null,
          input_base64: request.input_base64 ?? null,
          allow_public_pool: request.allow_public_pool === true,
          local_only: request.local_only === true,
        },
      });
      if (signal?.aborted) throw new Error("Capability request cancelled");
      return result;
    } finally {
      signal?.removeEventListener("abort", cancel);
    }
  },
  save: (artifact: CapabilityArtifact) =>
    invoke<boolean>("save_capability_artifact", {
      artifact: {
        capability_id: artifact.capability_id,
        output_mime: artifact.output_mime,
        artifact_sha256: artifact.artifact_sha256,
        output_text: artifact.output_text ?? null,
        output_base64: artifact.output_base64 ?? null,
      },
    }),
};
