<script lang="ts" module>
  // What `get_tools_hub` sends for a saved MCP secret; defined with its helpers in chatClient.ts.
  export { REDACTED_SECRET_SENTINEL } from "./chatClient";
</script>

<script lang="ts">
  import { open } from "@tauri-apps/plugin-dialog";
  import {
    REDACTED_SECRET_PLACEHOLDER,
    maskRedactedSecrets,
    restoreRedactedSecrets,
    toolsHubApi,
    type BuiltinToolsConfig,
    type DetectedChromiumBrowser,
    type ExternalMcpCandidate,
    type McpServerConfig,
    type McpTransport,
    type SkillDefinition,
    type ToolApprovalsPatch,
    type ToolsHubSnapshot,
  } from "./chatClient";
  import { formatMcpCatalogCounts } from "./mcpContext";

  interface Props {
    snapshot: ToolsHubSnapshot;
    initialTab?: "prompt" | "builtins" | "skills" | "mcp";
    onUpdate: (next: ToolsHubSnapshot) => void;
    onClose: () => void;
  }

  let { snapshot, initialTab = "builtins", onUpdate, onClose }: Props = $props();
  let tab = $state<"prompt" | "builtins" | "skills" | "mcp">("builtins");
  let promptDraft = $state("");
  let promptInitialized = false;
  let busy = $state(false);
  let statusError = $state<string | null>(null);
  let statusNotice = $state<string | null>(null);

  $effect(() => {
    if (!promptInitialized) {
      tab = initialTab;
      promptDraft = snapshot.state.system_prompt ?? "";
      promptInitialized = true;
    }
  });

  const liveDatePreview = $derived.by(() => {
    const now = new Date();
    const tz = Intl.DateTimeFormat().resolvedOptions().timeZone || "local time";
    const formatted = new Intl.DateTimeFormat("en-US", {
      weekday: "long",
      year: "numeric",
      month: "long",
      day: "numeric",
    }).format(now);
    return `${formatted} (${tz})`;
  });

  async function saveSystemPrompt() {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.updateSystemPrompt(promptDraft);
      onUpdate(next);
      promptDraft = next.state.system_prompt ?? "";
      statusNotice = promptDraft
        ? "System prompt saved for all future chats."
        : "Custom system prompt cleared (automatic date & chart grounding remains active).";
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  // Skill editor state
  let editingSkill = $state<SkillDefinition | null>(null);

  // MCP server editor state
  let editingServer = $state<{
    id: string;
    name: string;
    transport: McpTransport;
    command: string;
    argsText: string;
    envLines: string;
    url: string;
    headersLines: string;
    oauthClientId: string;
    enabled: boolean;
  } | null>(null);
  let discoveredExternal = $state<ExternalMcpCandidate[] | null>(null);
  let testingServerId = $state<string | null>(null);
  let signingInServerId = $state<string | null>(null);

  type ChromeDevToolsLevel = "slim" | "basic" | "all" | "custom";
  type ChromeBrowserMode = "visible" | "persistent" | "attach" | "headless";

  const CHROME_DEVTOOLS_PRESET_ID = "preset-chrome-devtools";
  const TAVILY_MCP_PRESET_ID = "preset-tavily-mcp";
  const TAVILY_MCP_URL = "https://mcp.tavily.com/mcp/";
  // Pinned, never @latest: npx would otherwise run whatever was published last.
  // 1.16.0 accepts every flag below; check them before moving the pin.
  const CHROME_DEVTOOLS_MCP_PACKAGE = "chrome-devtools-mcp@1.16.0";
  const DEFAULT_CDP_URL = "http://127.0.0.1:9222";
  const CHROME_BASIC_TOOLS = new Set([
    "list_pages",
    "new_page",
    "select_page",
    "close_page",
    "navigate_page",
    "wait_for",
    "take_snapshot",
    "evaluate_script",
    "take_screenshot",
    "click",
    "fill",
    "press_key",
  ]);

  let chromeCustomOpen = $state(false);
  let chromeToolFilter = $state("");
  let detectedBrowsers = $state<DetectedChromiumBrowser[]>([]);
  let persistentProfileDir = $state("");
  let customBrowserOpen = $state(false);
  let customBrowserPathDraft = $state("");
  let lastSelectedBrowserPath = $state("");
  let cdpUrlDraft = $state(DEFAULT_CDP_URL);
  let launchingBrowser = $state(false);
  let browsersReady = $state(false);
  let browsersLoaded = false;

  async function ensureBrowsersDetected(): Promise<DetectedChromiumBrowser[]> {
    if (browsersReady) return detectedBrowsers;
    try {
      const info = await toolsHubApi.detectChromiumBrowsers();
      detectedBrowsers = info.browsers;
      persistentProfileDir = info.persistent_profile_dir;
    } catch {
      // keep empty list if detection failed
    } finally {
      browsersLoaded = true;
      browsersReady = true;
    }
    return detectedBrowsers;
  }

  $effect(() => {
    if (!browsersLoaded) {
      browsersLoaded = true;
      void ensureBrowsersDetected();
    }
  });

  function getArgFlagValue(args: string[], flag: string): string {
    const eqPrefix = `${flag}=`;
    for (let i = 0; i < args.length; i += 1) {
      const arg = args[i];
      if (arg === flag && i + 1 < args.length) {
        return args[i + 1].trim();
      }
      if (arg.startsWith(eqPrefix)) {
        return arg.slice(eqPrefix.length).trim();
      }
    }
    return "";
  }

  let nodeRuntimeBusy = $state(false);
  const alwaysAllowedList = $derived(snapshot.state.always_allowed_tools ?? []);
  const nodeRuntime = $derived(snapshot.node_runtime);
  const chromeDevToolsServer = $derived(
    snapshot.state.mcp_servers.find(
      (s) =>
        s.id === CHROME_DEVTOOLS_PRESET_ID ||
        s.args.some((a) => a.includes("chrome-devtools-mcp")),
    ) ?? null,
  );
  const chromeDevToolsEnabled = $derived(
    Boolean(!snapshot.mcp_locked_by_tor && chromeDevToolsServer?.enabled),
  );
  const chromeDevToolsToolCount = $derived(
    chromeDevToolsServer
      ? chromeDevToolsServer.discovered_tools.filter((t) => t.enabled).length
      : 0,
  );
  const chromeDevToolsTotalCount = $derived(
    chromeDevToolsServer ? chromeDevToolsServer.discovered_tools.length : 0,
  );
  const hasGoogleChrome = $derived(detectedBrowsers.some((b) => b.id === "chrome"));
  const defaultDetectedBrowser = $derived(detectedBrowsers[0] ?? null);
  const chromeExecutablePath = $derived(
    getArgFlagValue(chromeDevToolsServer?.args ?? [], "--executablePath") ||
      getArgFlagValue(chromeDevToolsServer?.args ?? [], "-e") ||
      (chromeDevToolsServer?.preferred_browser_executable ?? "").trim() ||
      lastSelectedBrowserPath,
  );
  const chromeMatchedBrowser = $derived(
    detectedBrowsers.find((b) => b.executable_path === chromeExecutablePath) ?? null,
  );
  const chromeBrowserSelectValue = $derived.by(() => {
    if (customBrowserOpen) return "__custom__";
    if (!chromeExecutablePath) {
      if (hasGoogleChrome) return "";
      return defaultDetectedBrowser?.executable_path ?? "";
    }
    if (chromeMatchedBrowser) return chromeMatchedBrowser.executable_path;
    return "__custom__";
  });
  const chromeBrowserDisplayName = $derived.by(() => {
    if (chromeMatchedBrowser) return chromeMatchedBrowser.name;
    if (!chromeExecutablePath) {
      return hasGoogleChrome ? "Google Chrome" : (defaultDetectedBrowser?.name ?? "Chromium");
    }
    const seg = chromeExecutablePath.split(/[/\\]/).filter(Boolean).pop() ?? "Custom";
    return seg.replace(/\.exe$/i, "");
  });
  const chromeSupportsAutoConnect = $derived(
    Boolean(chromeMatchedBrowser?.supports_auto_connect || (!chromeExecutablePath && hasGoogleChrome)),
  );
  const chromeCurrentCdpUrl = $derived(
    getArgFlagValue(chromeDevToolsServer?.args ?? [], "--browserUrl") ||
      getArgFlagValue(chromeDevToolsServer?.args ?? [], "-u") ||
      DEFAULT_CDP_URL,
  );
  const chromeBrowserMode = $derived.by<ChromeBrowserMode>(() => {
    const args = chromeDevToolsServer?.args ?? [];
    if (
      args.includes("--auto-connect") ||
      args.includes("--autoConnect") ||
      Boolean(getArgFlagValue(args, "--browserUrl") || getArgFlagValue(args, "-u"))
    ) {
      return "attach";
    }
    if (args.includes("--headless")) return "headless";
    if (Boolean(getArgFlagValue(args, "--userDataDir"))) return "persistent";
    return "visible";
  });
  const chromeLevel = $derived.by<ChromeDevToolsLevel>(() => {
    if (chromeCustomOpen) return "custom";
    const srv = chromeDevToolsServer;
    if (!srv) return "basic";
    if (srv.args.includes("--slim")) return "slim";
    const tools = srv.discovered_tools;
    if (tools.length === 0) return "basic";
    const enabled = tools.filter((t) => t.enabled);
    if (enabled.length === tools.length) return "all";
    const basicMatches =
      enabled.length > 0 &&
      tools.every((t) => t.enabled === CHROME_BASIC_TOOLS.has(t.name));
    if (basicMatches) return "basic";
    return "custom";
  });
  const chromeFilteredTools = $derived.by(() => {
    const tools = chromeDevToolsServer?.discovered_tools ?? [];
    const q = chromeToolFilter.trim().toLowerCase();
    if (!q) return tools;
    return tools.filter(
      (t) =>
        t.name.toLowerCase().includes(q) ||
        (t.description ?? "").toLowerCase().includes(q),
    );
  });

  $effect(() => {
    if (chromeExecutablePath && !chromeMatchedBrowser) {
      customBrowserPathDraft = chromeExecutablePath;
    }
  });
  $effect(() => {
    cdpUrlDraft = chromeCurrentCdpUrl;
  });

  function buildChromeDevToolsArgs(
    level: ChromeDevToolsLevel,
    mode: ChromeBrowserMode,
    executablePath = chromeExecutablePath,
    cdpUrl = chromeCurrentCdpUrl,
  ): string[] {
    const args = [
      "-y",
      CHROME_DEVTOOLS_MCP_PACKAGE,
      "--no-usage-statistics",
      "--no-performance-crux",
    ];
    const cleanExec = executablePath.trim();
    const matched = detectedBrowsers.find((b) => b.executable_path === cleanExec) ?? null;
    const canAutoConnect = Boolean(
      matched?.supports_auto_connect || (!cleanExec && hasGoogleChrome),
    );

    if (mode === "attach") {
      if (canAutoConnect) {
        args.push("--auto-connect");
      } else {
        args.push("--browserUrl", cdpUrl.trim() || DEFAULT_CDP_URL);
      }
      // Preserve selected browser executable path so UI remembers Edge/Brave
      // even while in Attach mode (chrome-devtools-mcp ignores it when --browserUrl is set,
      // wait: keep --executablePath ONLY for launched modes to avoid CLI conflict).
    } else if (mode === "persistent") {
      if (persistentProfileDir) {
        args.push("--userDataDir", persistentProfileDir);
      }
      if (cleanExec) {
        args.push(
          "--executablePath",
          cleanExec,
          "--chromeArg=--no-first-run",
          "--chromeArg=--disable-background-mode",
        );
      }
    } else if (mode === "headless") {
      args.push("--isolated", "--headless");
      if (cleanExec) {
        args.push(
          "--executablePath",
          cleanExec,
          "--chromeArg=--no-first-run",
          "--chromeArg=--disable-background-mode",
        );
      }
    } else {
      args.push("--isolated");
      if (cleanExec) {
        args.push(
          "--executablePath",
          cleanExec,
          "--chromeArg=--no-first-run",
          "--chromeArg=--disable-background-mode",
        );
      }
    }
    if (level === "slim") {
      args.push("--slim");
    }
    return args;
  }

  function applyToolSetFilter(
    server: McpServerConfig,
    mode: "basic" | "all" | "none",
  ): McpServerConfig {
    return {
      ...server,
      discovered_tools: server.discovered_tools.map((t) => ({
        ...t,
        enabled:
          mode === "all"
            ? true
            : mode === "none"
              ? false
              : CHROME_BASIC_TOOLS.has(t.name),
      })),
    };
  }

  function toolDisplayName(wireName: string): string {
    const match = snapshot.active_tool_definitions.find((t) => t.name === wireName);
    if (match) return match.display_name;
    switch (wireName) {
      case "web_search":
        return "Web Search";
      case "web_fetch":
        return "Web Fetch";
      case "list_local_folder":
        return "List Local Folder";
      case "read_local_file":
        return "Read Local File";
      default:
        return wireName;
    }
  }

  async function saveToolApprovals(patch: ToolApprovalsPatch, notice?: string) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.updateToolApprovals(patch);
      onUpdate(next);
      if (notice) statusNotice = notice;
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  function clearFeedback() {
    statusError = null;
    statusNotice = null;
  }

  async function saveBuiltins(patch: Partial<BuiltinToolsConfig>) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.updateBuiltins({
        ...snapshot.state.builtins,
        ...patch,
      });
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function installOrUpdateNodeRuntime(enableChromeAfter = false) {
    clearFeedback();
    if (snapshot.mcp_locked_by_tor) {
      statusError = "Managed Node.js runtime is disabled in Tor / TailsOS mode.";
      return;
    }
    const updating = Boolean(nodeRuntime.managed_installed_version);
    nodeRuntimeBusy = true;
    busy = true;
    statusNotice = updating
      ? `Updating managed Node.js to v${nodeRuntime.managed_target_version} LTS (verifying SHA-256)…`
      : `Installing portable Node.js v${nodeRuntime.managed_target_version} LTS from nodejs.org (verifying SHA-256)…`;
    try {
      const next = await toolsHubApi.installOrUpdateManagedNodeRuntime();
      onUpdate(next);
      statusNotice = updating
        ? `Updated managed Node.js to v${next.node_runtime.managed_installed_version ?? next.node_runtime.managed_target_version} LTS (SHA-256 verified).`
        : `Installed portable Node.js v${next.node_runtime.managed_installed_version ?? next.node_runtime.managed_target_version} LTS (SHA-256 verified).`;
      if (enableChromeAfter) {
        nodeRuntimeBusy = false;
        busy = false;
        await toggleChromeDevTools(true);
        return;
      }
    } catch (err) {
      statusNotice = null;
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      nodeRuntimeBusy = false;
      busy = false;
    }
  }

  async function removeManagedNodeRuntime() {
    clearFeedback();
    nodeRuntimeBusy = true;
    busy = true;
    statusNotice = "Removing LUCID's managed Node.js runtime…";
    try {
      const next = await toolsHubApi.removeManagedNodeRuntime();
      onUpdate(next);
      statusNotice = "Removed LUCID's managed Node.js runtime.";
    } catch (err) {
      statusNotice = null;
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      nodeRuntimeBusy = false;
      busy = false;
    }
  }

  async function toggleChromeDevTools(enable: boolean) {
    clearFeedback();
    if (snapshot.mcp_locked_by_tor) {
      statusError = "Browser automation MCP is disabled in Tor / TailsOS mode.";
      return;
    }
    const browsers = enable ? await ensureBrowsersDetected() : detectedBrowsers;
    const chromeInstalled = browsers.some((b) => b.id === "chrome");
    const preferredFallback = browsers[0] ?? null;

    const existing = chromeDevToolsServer;
    const existingExec = existing
      ? getArgFlagValue(existing.args, "--executablePath") ||
        getArgFlagValue(existing.args, "-e") ||
        (existing.preferred_browser_executable ?? "").trim()
      : "";
    if (enable && !existingExec && !chromeInstalled && !preferredFallback) {
      statusError =
        "No Chromium browser (Microsoft Edge, Google Chrome, Brave, Vivaldi, or Chromium) was found on this device. Install one and try again.";
      return;
    }

    const chosenExec =
      existingExec || (chromeInstalled ? "" : (preferredFallback?.executable_path ?? ""));
    const chosenBrowserName =
      browsers.find((b) => b.executable_path === chosenExec)?.name ??
      (chromeInstalled ? "Google Chrome" : (preferredFallback?.name ?? "Chromium"));
    const chosenIsEdgeOrNonChrome =
      Boolean(chosenExec) && !browsers.find((b) => b.executable_path === chosenExec)?.supports_auto_connect;
    // Non-Chrome Chromium browsers (especially Microsoft Edge on Windows 11)
    // work far more reliably via LUCID's native loopback CDP auto-launcher
    // (`--browserUrl`) than Puppeteer's `--remote-debugging-pipe` spawn.
    const defaultFreshMode: ChromeBrowserMode = chosenIsEdgeOrNonChrome ? "attach" : "visible";

    const isFresh = !existing || existing.discovered_tools.length === 0;
    const serverId = existing?.id ?? CHROME_DEVTOOLS_PRESET_ID;
    const upgradedArgs =
      existing && !existingExec && chosenExec
        ? buildChromeDevToolsArgs(chromeLevel, defaultFreshMode, chosenExec)
        : existing
          ? existing.args
          : buildChromeDevToolsArgs("basic", defaultFreshMode, chosenExec);

    const serverConfig: McpServerConfig = existing
      ? {
          ...existing,
          args: upgradedArgs,
          preferred_browser_executable: chosenExec || existing.preferred_browser_executable || null,
          enabled: enable,
        }
      : {
          id: serverId,
          name: "Chrome DevTools",
          transport: "stdio",
          command: "npx",
          args: upgradedArgs,
          env: {},
          url: "",
          headers: {},
          enabled: enable,
          discovered_tools: [],
          last_status: null,
          preferred_browser_executable: chosenExec || null,
        };

    busy = true;
    if (enable) {
      testingServerId = serverId;
      statusNotice = !isFresh
        ? `Enabling ${chosenBrowserName} DevTools MCP…`
        : `Connecting to ${chosenBrowserName} via DevTools MCP (first run downloads chrome-devtools-mcp via npx)…`;
    }
    try {
      let next = await toolsHubApi.saveMcpServer(serverConfig);
      onUpdate(next);
      if (enable && isFresh) {
        try {
          next = await toolsHubApi.testMcpServer(serverId);
          // Default fresh setup to Basic (12 browsing tools)
          // so prompt overhead stays lean while full All / Custom stay 1 click away.
          const probed = next.state.mcp_servers.find((s) => s.id === serverId);
          if (probed && !probed.args.includes("--slim") && probed.discovered_tools.length > 0) {
            next = await toolsHubApi.saveMcpServer(applyToolSetFilter(probed, "basic"));
          }
          onUpdate(next);
          statusNotice =
            defaultFreshMode === "attach"
              ? `Browser connected (Basic browsing tools · Auto-launch ${chosenBrowserName} CDP).`
              : `Browser connected (Basic browsing tools · Visible ${chosenBrowserName}).`;
        } catch (err) {
          // Roll back enabled state so checkbox stays honest if npx / browser failed.
          const rolledBack = await toolsHubApi.saveMcpServer({
            ...serverConfig,
            enabled: false,
            last_status: `Error: ${err instanceof Error ? err.message : String(err)}`,
          });
          onUpdate(rolledBack);
          statusNotice = null;
          statusError = err instanceof Error ? err.message : String(err);
        }
      } else if (!enable) {
        chromeCustomOpen = false;
        statusNotice = "Browser automation disabled and session closed.";
      } else {
        statusNotice = `${chosenBrowserName} browser tools enabled.`;
      }
    } catch (err) {
      statusNotice = null;
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      testingServerId = null;
      busy = false;
    }
  }

  async function setChromeLevel(nextLevel: ChromeDevToolsLevel) {
    const srv = chromeDevToolsServer;
    if (!srv || busy) return;
    clearFeedback();

    const currentlySlim = srv.args.includes("--slim");
    const wantsSlim = nextLevel === "slim";

    if (nextLevel === "custom") {
      chromeCustomOpen = true;
      if (!currentlySlim && srv.discovered_tools.length > 3) {
        return;
      }
    } else {
      chromeCustomOpen = false;
    }

    busy = true;
    const needsReprobe = currentlySlim !== wantsSlim || srv.discovered_tools.length === 0;
    if (needsReprobe) {
      testingServerId = srv.id;
      statusNotice = wantsSlim
        ? "Switching Chrome DevTools to Slim (3 tools)…"
        : "Loading full Chrome DevTools toolset…";
    }
    try {
      const updatedArgs = buildChromeDevToolsArgs(nextLevel, chromeBrowserMode);
      let next = await toolsHubApi.saveMcpServer({
        ...srv,
        args: updatedArgs,
      });
      onUpdate(next);

      if (needsReprobe) {
        next = await toolsHubApi.testMcpServer(srv.id);
        onUpdate(next);
      }

      const latest = next.state.mcp_servers.find((s) => s.id === srv.id);
      if (latest && !wantsSlim) {
        if (nextLevel === "basic") {
          next = await toolsHubApi.saveMcpServer(applyToolSetFilter(latest, "basic"));
          onUpdate(next);
        } else if (nextLevel === "all") {
          next = await toolsHubApi.saveMcpServer(applyToolSetFilter(latest, "all"));
          onUpdate(next);
        }
      }
      statusNotice =
        nextLevel === "slim"
          ? "Chrome DevTools set to Slim (navigate, evaluate, screenshot)."
          : nextLevel === "basic"
            ? "Chrome DevTools set to Basic (12 browsing & snapshot tools)."
            : nextLevel === "all"
              ? `Chrome DevTools set to All (${latest?.discovered_tools.length ?? 0} tools).`
              : "Custom mode active — toggle any Chrome DevTools tool below.";
    } catch (err) {
      statusNotice = null;
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      testingServerId = null;
      busy = false;
    }
  }

  async function setChromeBrowserMode(nextMode: ChromeBrowserMode) {
    const srv = chromeDevToolsServer;
    if (!srv || busy || chromeBrowserMode === nextMode) return;
    clearFeedback();
    busy = true;
    try {
      const updatedArgs = buildChromeDevToolsArgs(
        chromeLevel,
        nextMode,
        chromeExecutablePath,
        cdpUrlDraft,
      );
      const next = await toolsHubApi.saveMcpServer({
        ...srv,
        args: updatedArgs,
        preferred_browser_executable: chromeExecutablePath || null,
      });
      onUpdate(next);
      statusNotice =
        nextMode === "attach"
          ? chromeSupportsAutoConnect
            ? "Browser mode set to Attach (connects to your running Chrome 144+ tabs)."
            : `Browser mode set to Attach via CDP (${cdpUrlDraft.trim() || DEFAULT_CDP_URL}).`
          : nextMode === "persistent"
            ? `Browser mode set to Persistent (${chromeBrowserDisplayName} keeps logins in LUCID's dedicated profile).`
            : nextMode === "headless"
              ? `Browser mode set to Headless (${chromeBrowserDisplayName} runs silently in the background).`
              : `Browser mode set to Visible (${chromeBrowserDisplayName} opens an isolated window).`;
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function selectChromiumBrowser(value: string) {
    const srv = chromeDevToolsServer;
    if (!srv || busy) return;
    if (value === "__custom__") {
      customBrowserOpen = true;
      customBrowserPathDraft = chromeExecutablePath;
      return;
    }
    customBrowserOpen = false;
    await applyChromiumExecutable(value);
  }

  async function applyChromiumExecutable(execPath: string) {
    const srv = chromeDevToolsServer;
    if (!srv || busy) return;
    clearFeedback();
    busy = true;
    try {
      const cleanPath = execPath.trim();
      lastSelectedBrowserPath = cleanPath;
      const updatedArgs = buildChromeDevToolsArgs(
        chromeLevel,
        chromeBrowserMode,
        cleanPath,
        cdpUrlDraft,
      );
      const next = await toolsHubApi.saveMcpServer({
        ...srv,
        args: updatedArgs,
        preferred_browser_executable: cleanPath || null,
      });
      onUpdate(next);
      const matched = detectedBrowsers.find((b) => b.executable_path === cleanPath);
      const label = matched?.name ?? (cleanPath ? cleanPath : "Default Chrome");
      statusNotice = `Browser set to ${label}. Next browser tool call will use it.`;
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function browseCustomBrowserBinary() {
    clearFeedback();
    const chosen = await open({
      directory: false,
      multiple: false,
      title: "Select Chromium browser executable (Chrome, Edge, Brave, Chromium…)",
    });
    if (typeof chosen !== "string" || !chosen.trim()) return;
    customBrowserPathDraft = chosen;
    await applyChromiumExecutable(chosen);
  }

  async function applyCdpEndpoint() {
    const srv = chromeDevToolsServer;
    if (!srv || busy) return;
    clearFeedback();
    const raw = cdpUrlDraft.trim();
    let parsed: URL;
    try {
      parsed = new URL(raw);
    } catch {
      statusError = "Enter a valid loopback CDP URL such as http://127.0.0.1:9222.";
      return;
    }
    const isLoopback =
      (parsed.protocol === "http:" || parsed.protocol === "https:") &&
      (parsed.hostname === "127.0.0.1" || parsed.hostname === "localhost" || parsed.hostname === "::1");
    if (!isLoopback) {
      statusError = "For safety, Attach CDP URL must target loopback (127.0.0.1 or localhost).";
      return;
    }
    busy = true;
    try {
      const args = [
        "-y",
        CHROME_DEVTOOLS_MCP_PACKAGE,
        "--no-usage-statistics",
        "--no-performance-crux",
        "--browserUrl",
        raw,
      ];
      if (chromeLevel === "slim") args.push("--slim");
      const next = await toolsHubApi.saveMcpServer({
        ...srv,
        args,
        preferred_browser_executable: chromeExecutablePath || null,
      });
      onUpdate(next);
      statusNotice = `Attach endpoint set to ${raw}.`;
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function launchSelectedBrowser() {
    const srv = chromeDevToolsServer;
    if (!srv || busy || launchingBrowser) return;
    clearFeedback();
    launchingBrowser = true;
    try {
      const targetUrl = cdpUrlDraft.trim() || DEFAULT_CDP_URL;
      const outcome = await toolsHubApi.launchChromiumBrowser(
        chromeExecutablePath || null,
        targetUrl,
      );
      // Ensure Attach mode points at this loopback CDP endpoint so next chat
      // tool call attaches straight to the running window (works for Chrome, Edge, Brave).
      if (chromeBrowserMode === "attach" && !getArgFlagValue(srv.args, "--browserUrl")) {
        const args = [
          "-y",
          CHROME_DEVTOOLS_MCP_PACKAGE,
          "--no-usage-statistics",
          "--no-performance-crux",
          "--browserUrl",
          outcome.cdp_url,
        ];
        if (chromeLevel === "slim") args.push("--slim");
        const next = await toolsHubApi.saveMcpServer({
          ...srv,
          args,
          preferred_browser_executable: chromeExecutablePath || null,
        });
        onUpdate(next);
      }
      statusNotice = outcome.already_running
        ? `${outcome.browser_name} is already listening on ${outcome.cdp_url} — ready to attach.`
        : `Launched ${outcome.browser_name} on ${outcome.cdp_url}. Sign into any sites you want LUCID to see.`;
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      launchingBrowser = false;
    }
  }

  async function setChromeCustomPreset(mode: "basic" | "all" | "none") {
    const srv = chromeDevToolsServer;
    if (!srv || busy) return;
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveMcpServer(applyToolSetFilter(srv, mode));
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function addApprovedFolder() {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.updateBuiltins(snapshot.state.builtins, true);
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function removeApprovedFolder(folder: string) {
    const nextFolders = snapshot.state.builtins.allowed_folders.filter((f) => f !== folder);
    await saveBuiltins({
      allowed_folders: nextFolders,
      local_files: nextFolders.length > 0 ? snapshot.state.builtins.local_files : false,
    });
  }

  function startNewSkill() {
    clearFeedback();
    editingSkill = {
      id: "",
      name: "",
      trigger: "",
      description: "",
      instructions: "",
      enabled: true,
      attached_tools: [],
    };
  }

  async function submitSkill() {
    if (!editingSkill) return;
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveSkill(editingSkill);
      onUpdate(next);
      editingSkill = null;
      statusNotice = "Skill saved.";
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function toggleSkill(skill: SkillDefinition) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveSkill({ ...skill, enabled: !skill.enabled });
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function removeSkill(skillId: string) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.deleteSkill(skillId);
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function importSkillMd() {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.importSkillFile();
      if (!next) return;
      onUpdate(next);
      statusNotice = "Imported skill from Markdown file.";
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  function startNewMcpServer() {
    clearFeedback();
    editingServer = {
      id: "",
      name: "",
      transport: "stdio",
      command: "npx",
      argsText: "",
      envLines: "",
      url: "",
      headersLines: "",
      oauthClientId: "",
      enabled: true,
    };
  }

  const SAVED_SECRET_HINT =
    "Saved values stay hidden. Leave “Saved (hidden)” as it is to keep one, replace it to change it, or delete the line to remove it.";

  function startEditMcpServer(server: McpServerConfig) {
    clearFeedback();
    editingServer = {
      id: server.id,
      name: server.name,
      transport: server.transport ?? "stdio",
      command: server.command,
      argsText: server.args.join(" "),
      // Saved secrets never reach this view: they read as the placeholder.
      envLines: Object.entries(maskRedactedSecrets(server.env))
        .map(([k, v]) => `${k}=${v}`)
        .join("\n"),
      url: server.url ?? "",
      oauthClientId: server.oauth_client_id ?? "",
      headersLines: Object.entries(maskRedactedSecrets(server.headers))
        .map(([k, v]) => `${k}: ${v}`)
        .join("\n"),
      enabled: server.enabled,
    };
  }

  function splitArgs(raw: string): string[] {
    const out: string[] = [];
    let current = "";
    let quote: string | null = null;
    for (const ch of raw.trim()) {
      if (quote) {
        if (ch === quote) quote = null;
        else current += ch;
      } else if (ch === '"' || ch === "'") {
        quote = ch;
      } else if (/\s/.test(ch)) {
        if (current) {
          out.push(current);
          current = "";
        }
      } else {
        current += ch;
      }
    }
    if (current) out.push(current);
    return out;
  }

  function parseEnvLines(raw: string): Record<string, string> {
    const env: Record<string, string> = {};
    for (const line of raw.split("\n")) {
      const trimmed = line.trim();
      if (!trimmed || trimmed.startsWith("#")) continue;
      const eq = trimmed.indexOf("=");
      if (eq > 0) {
        env[trimmed.slice(0, eq).trim()] = trimmed.slice(eq + 1).trim();
      }
    }
    return env;
  }

  function parseHeaderLines(raw: string): Record<string, string> {
    const headers: Record<string, string> = {};
    for (const line of raw.split("\n")) {
      const trimmed = line.trim();
      if (!trimmed || trimmed.startsWith("#")) continue;
      const colon = trimmed.indexOf(":");
      const eq = trimmed.indexOf("=");
      const sep = colon > 0 ? colon : eq;
      if (sep > 0) {
        headers[trimmed.slice(0, sep).trim()] = trimmed.slice(sep + 1).trim();
      }
    }
    return headers;
  }

  async function submitMcpServer() {
    if (!editingServer) return;
    clearFeedback();
    const existing = snapshot.state.mcp_servers.find((s) => s.id === editingServer?.id);
    const isHttp = editingServer.transport === "http";
    // A hidden secret left as "Saved (hidden)" is kept; a new value replaces it.
    const env = restoreRedactedSecrets(isHttp ? {} : parseEnvLines(editingServer.envLines), existing?.env);
    const headers = restoreRedactedSecrets(
      isHttp ? parseHeaderLines(editingServer.headersLines) : {},
      existing?.headers,
    );
    const missing = [...headers.missing, ...env.missing];
    if (missing.length > 0) {
      statusError = `Enter a value for ${missing.join(", ")}: only a saved key keeps its hidden value.`;
      return;
    }
    busy = true;
    try {
      const next = await toolsHubApi.saveMcpServer({
        id: editingServer.id,
        name: editingServer.name.trim(),
        transport: editingServer.transport,
        command: isHttp ? "" : editingServer.command.trim(),
        args: isHttp ? [] : splitArgs(editingServer.argsText),
        env: env.values,
        url: isHttp ? editingServer.url.trim() : "",
        headers: headers.values,
        oauth_client_id: isHttp ? editingServer.oauthClientId.trim() || null : null,
        enabled: editingServer.enabled,
        discovered_tools: existing?.discovered_tools ?? [],
        last_status: existing?.last_status ?? null,
        protocol_version: existing?.protocol_version ?? null,
        server_instructions: existing?.server_instructions ?? null,
        tools_cache_ttl_ms: existing?.tools_cache_ttl_ms ?? null,
      });
      onUpdate(next);
      editingServer = null;
      statusNotice = "MCP server saved. Click Test & Discover to load its tools.";
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function refreshAfterMcpError() {
    try {
      onUpdate(await toolsHubApi.get());
    } catch {
      // Keep the original error if the snapshot refresh also fails.
    }
  }

  let hasTavilyMcp = $derived(
    snapshot.state.mcp_servers.some(
      (s) =>
        s.id === TAVILY_MCP_PRESET_ID ||
        (s.url ?? "").trim().toLowerCase().startsWith("https://mcp.tavily.com/"),
    ),
  );

  async function addTavilyMcpPreset() {
    if (busy || snapshot.mcp_locked_by_tor || hasTavilyMcp) return;
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveMcpServer({
        id: TAVILY_MCP_PRESET_ID,
        name: "Tavily",
        transport: "http",
        command: "",
        args: [],
        env: {},
        url: TAVILY_MCP_URL,
        headers: {},
        oauth_client_id: null,
        enabled: true,
        discovered_tools: [],
        last_status: null,
        protocol_version: null,
        server_instructions: null,
        tools_cache_ttl_ms: null,
      });
      onUpdate(next);
      testingServerId = TAVILY_MCP_PRESET_ID;
      try {
        const probed = await toolsHubApi.testMcpServer(TAVILY_MCP_PRESET_ID);
        onUpdate(probed);
        statusNotice = "Tavily MCP connected (Search, Extract, Crawl, Map, Research).";
      } catch (err) {
        const msg = err instanceof Error ? err.message : String(err);
        await refreshAfterMcpError();
        statusNotice = msg.toLowerCase().includes("sign in") || msg.includes("401")
          ? "Tavily MCP added — click Sign in (OAuth) or Edit to add your Tavily API key."
          : `Tavily MCP added. ${msg}`;
      } finally {
        testingServerId = null;
      }
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function testMcpServer(serverId: string, signedIn = false) {
    clearFeedback();
    testingServerId = serverId;
    try {
      const next = await toolsHubApi.testMcpServer(serverId);
      onUpdate(next);
      statusNotice = "Connected and updated available tools.";
    } catch (err) {
      const message = err instanceof Error ? err.message : String(err);
      statusError = signedIn ? `Sign-in succeeded, but tool discovery failed. ${message}` : message;
      await refreshAfterMcpError();
    } finally {
      testingServerId = null;
    }
  }

  async function toggleMcpOAuth(server: McpServerConfig) {
    clearFeedback();
    busy = true;
    try {
      if (server.oauth_store_unreadable || server.oauth_connected) {
        onUpdate(await toolsHubApi.disconnectMcpOAuth(server.id));
        statusNotice = server.oauth_store_unreadable
          ? "Moved the unreadable OAuth store aside. Sign in again on each HTTP MCP server."
          : `Disconnected OAuth for ${server.name} on this device.`;
        return;
      }
      signingInServerId = server.id;
      onUpdate(await toolsHubApi.startMcpOAuth(server.id));
      signingInServerId = null;
      await testMcpServer(server.id, true);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
      await refreshAfterMcpError();
    } finally {
      signingInServerId = null;
      busy = false;
    }
  }

  async function toggleMcpServer(server: McpServerConfig) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveMcpServer({ ...server, enabled: !server.enabled });
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function toggleMcpTool(server: McpServerConfig, toolName: string) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveMcpServer({
        ...server,
        discovered_tools: server.discovered_tools.map((t) =>
          t.name === toolName ? { ...t, enabled: !t.enabled } : t,
        ),
      });
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function removeMcpServer(serverId: string) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.deleteMcpServer(serverId);
      onUpdate(next);
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function scanExternalMcp() {
    clearFeedback();
    busy = true;
    try {
      discoveredExternal = await toolsHubApi.discoverExternalMcp();
      if (discoveredExternal.length === 0) {
        statusNotice = "No Claude Desktop, Cursor, or Antigravity MCP servers found on this device.";
      }
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }

  async function importExternalMcp(candidate: ExternalMcpCandidate) {
    clearFeedback();
    busy = true;
    try {
      const next = await toolsHubApi.saveMcpServer({
        id: "",
        name: candidate.name,
        transport: candidate.transport ?? "stdio",
        command: candidate.command,
        args: candidate.args,
        env: candidate.env,
        url: candidate.url ?? "",
        headers: candidate.headers ?? {},
        enabled: true,
        discovered_tools: [],
        last_status: `Imported from ${candidate.source_app}`,
      });
      onUpdate(next);
      statusNotice = `Imported "${candidate.name}" from ${candidate.source_app}. Click Test & Discover to load its tools.`;
    } catch (err) {
      statusError = err instanceof Error ? err.message : String(err);
    } finally {
      busy = false;
    }
  }
</script>

<div class="hub-backdrop" role="dialog" aria-modal="true" aria-label="Tools, Skills, and MCP">
  <div class="hub-sheet">
    <header class="hub-header">
      <div>
        <h3>Tools &amp; Skills</h3>
        <p class="hub-sub">
          Everything runs locally on this device after Ed25519 receipt verification. Zero JSON editing.
        </p>
      </div>
      <button
        type="button"
        class="ghost hub-close-btn"
        onclick={onClose}
        aria-label="Close"
        title="Close (Esc)"
      >
        <svg viewBox="0 0 20 20" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true">
          <path d="M5 5l10 10M15 5 5 15" />
        </svg>
      </button>
    </header>

    <div class="hub-tabs" role="tablist">
      <button
        class="hub-tab"
        class:active={tab === "prompt"}
        onclick={() => {
          clearFeedback();
          tab = "prompt";
        }}
        role="tab"
        aria-selected={tab === "prompt"}
      >
        System Prompt{#if (snapshot.state.system_prompt ?? "").trim()} · On{/if}
      </button>
      <button
        class="hub-tab"
        class:active={tab === "builtins"}
        onclick={() => {
          clearFeedback();
          tab = "builtins";
        }}
        role="tab"
        aria-selected={tab === "builtins"}
      >
        Built-In Tools
      </button>
      <button
        class="hub-tab"
        class:active={tab === "skills"}
        onclick={() => {
          clearFeedback();
          tab = "skills";
        }}
        role="tab"
        aria-selected={tab === "skills"}
      >
        Skills ({snapshot.state.skills.filter((s) => s.enabled).length}/{snapshot.state.skills.length})
      </button>
      <button
        class="hub-tab"
        class:active={tab === "mcp"}
        onclick={() => {
          clearFeedback();
          tab = "mcp";
        }}
        role="tab"
        aria-selected={tab === "mcp"}
      >
        MCP Servers ({snapshot.state.mcp_servers.length})
      </button>
    </div>

    {#if statusError}
      <div class="hub-banner error">{statusError}</div>
    {/if}
    {#if statusNotice}
      <div class="hub-banner ok">{statusNotice}</div>
    {/if}

    <div class="hub-body">
      {#if tab === "prompt"}
        <div class="prompt-panel">
          <div class="prompt-grounding-card">
            <div class="tool-title">
              <strong>Automatic Grounding (Always On)</strong>
              <span class="mini-pill">Local Clock</span>
            </div>
            <p class="prompt-note">
              Every chat automatically receives today’s real date (<strong>{liveDatePreview}</strong>),
              instructions to anchor web searches to today rather than training cutoff dates, and
              LUCID’s native interactive rendering capabilities (<code>```chart</code> Chart.js JSON,
              <code>```mermaid</code> diagrams, KaTeX math, and sandboxed HTML/SVG).
            </p>
          </div>

          <label class="prompt-editor-label">
            <div class="prompt-editor-head">
              <strong>Custom System Instructions</strong>
              <span class="prompt-counter">{promptDraft.length} / 8192</span>
            </div>
            <textarea
              class="prompt-textarea"
              rows="8"
              maxlength="8192"
              placeholder="Optional instructions applied to every chat (e.g., tone, coding conventions, domain context, preferred citation format)…"
              bind:value={promptDraft}
              disabled={busy}
            ></textarea>
          </label>

          <div class="prompt-actions">
            <button
              type="button"
              class="primary small"
              onclick={saveSystemPrompt}
              disabled={busy || promptDraft.trim() === (snapshot.state.system_prompt ?? "").trim()}
            >
              Save System Prompt
            </button>
            {#if promptDraft.trim().length > 0 || (snapshot.state.system_prompt ?? "").trim().length > 0}
              <button
                type="button"
                class="ghost small"
                onclick={() => {
                  promptDraft = "";
                  void saveSystemPrompt();
                }}
                disabled={busy}
              >
                Clear
              </button>
            {/if}
          </div>
        </div>
      {:else if tab === "builtins"}
        <div class="card-list">
          <label class="tool-card">
            <div class="tool-info">
              <div class="tool-title">
                <strong>Date &amp; Time</strong>
                <span class="mini-pill">Local</span>
              </div>
              <span class="tool-desc">Lets models check the current UTC date and time.</span>
            </div>
            <input
              type="checkbox"
              checked={snapshot.state.builtins.date_time}
              disabled={busy}
              onchange={(e) => saveBuiltins({ date_time: e.currentTarget.checked })}
            />
          </label>

          <label class="tool-card">
            <div class="tool-info">
              <div class="tool-title">
                <strong>Calculator</strong>
                <span class="mini-pill">Local</span>
              </div>
              <span class="tool-desc">Exact Rust arithmetic evaluator (zero eval or shell access).</span>
            </div>
            <input
              type="checkbox"
              checked={snapshot.state.builtins.calculate}
              disabled={busy}
              onchange={(e) => saveBuiltins({ calculate: e.currentTarget.checked })}
            />
          </label>

          <div class="tool-card column">
            <label class="tool-row">
              <div class="tool-info">
                <div class="tool-title">
                  <strong>Web Search (DuckDuckGo)</strong>
                  {#if snapshot.tor_active}
                    <span class="mini-pill tor">Tor .onion · socks5h</span>
                  {:else}
                    <span class="mini-pill">No API key</span>
                  {/if}
                </div>
                <span class="tool-desc">
                  {#if snapshot.tor_active}
                    Fail-closed over your Tor SOCKS5h proxy using DuckDuckGo’s official .onion service.
                  {:else}
                    Searches DuckDuckGo HTML directly from this device.
                  {/if}
                </span>
              </div>
              <input
                type="checkbox"
                checked={snapshot.state.builtins.web_search}
                disabled={busy}
                onchange={(e) => saveBuiltins({ web_search: e.currentTarget.checked })}
              />
            </label>
            {#if snapshot.state.builtins.web_search}
              <label class="tool-sub-toggle">
                <span>Always allow without asking (Local &amp; Trusted Circle)</span>
                <input
                  type="checkbox"
                  checked={alwaysAllowedList.includes("web_search")}
                  disabled={busy}
                  onchange={(e) =>
                    saveToolApprovals(
                      e.currentTarget.checked
                        ? { add_always_allowed_tool: "web_search" }
                        : { remove_always_allowed_tool: "web_search" },
                    )}
                />
              </label>
            {/if}
          </div>

          <div class="tool-card column">
            <label class="tool-row">
              <div class="tool-info">
                <div class="tool-title">
                  <strong>Web Fetch</strong>
                  {#if snapshot.tor_active}
                    <span class="mini-pill tor">Tor · .onion ready</span>
                  {:else}
                    <span class="mini-pill">SSRF-protected</span>
                  {/if}
                </div>
                <span class="tool-desc">
                  Reads public web pages (and .onion pages in Tor mode); blocks loopback and LAN IPs.
                </span>
              </div>
              <input
                type="checkbox"
                checked={snapshot.state.builtins.web_fetch}
                disabled={busy}
                onchange={(e) => saveBuiltins({ web_fetch: e.currentTarget.checked })}
              />
            </label>
            {#if snapshot.state.builtins.web_fetch}
              <label class="tool-sub-toggle">
                <span>Always allow without asking (Local &amp; Trusted Circle)</span>
                <input
                  type="checkbox"
                  checked={alwaysAllowedList.includes("web_fetch")}
                  disabled={busy}
                  onchange={(e) =>
                    saveToolApprovals(
                      e.currentTarget.checked
                        ? { add_always_allowed_tool: "web_fetch" }
                        : { remove_always_allowed_tool: "web_fetch" },
                    )}
                />
              </label>
            {/if}
          </div>

          <div class="tool-card column">
            <div class="tool-row">
              <div class="tool-info">
                <div class="tool-title">
                  <strong>Web Browser</strong>
                  {#if snapshot.mcp_locked_by_tor}
                    <span class="mini-pill tor">Locked by Tor</span>
                  {:else if testingServerId === (chromeDevToolsServer?.id ?? CHROME_DEVTOOLS_PRESET_ID)}
                    <span class="mini-pill">Connecting…</span>
                  {:else if chromeDevToolsEnabled && chromeDevToolsTotalCount > 0}
                    <span class="mini-pill">
                      {chromeDevToolsToolCount}/{chromeDevToolsTotalCount} tools · {chromeBrowserDisplayName} · {chromeBrowserMode === "attach"
                        ? "Attach"
                        : chromeBrowserMode === "persistent"
                          ? "Persistent"
                          : chromeBrowserMode === "headless"
                            ? "Headless"
                            : "Visible"}
                    </span>
                    {#if chromeDevToolsServer?.protocol_version}
                      <span class="mini-pill">MCP {chromeDevToolsServer.protocol_version}</span>
                    {/if}
                  {:else if browsersReady && detectedBrowsers.length === 0 && !chromeExecutablePath}
                    <span class="mini-pill">No Chromium browser found</span>
                  {:else if defaultDetectedBrowser}
                    <span class="mini-pill">{defaultDetectedBrowser.name} · MCP</span>
                  {:else}
                    <span class="mini-pill">Browser · MCP</span>
                  {/if}
                </div>
                <span class="tool-desc">
                  {#if snapshot.mcp_locked_by_tor}
                    Disabled in Tor / TailsOS mode because external browser processes cannot be enforced through SOCKS5h.
                  {:else}
                    Gives LUCID a real Chromium browser (Chrome, Edge, Brave, Vivaldi, or Chromium) for live JS-rendered and logged-in web pages via Chrome DevTools MCP. Zero telemetry; requires Node.js (npx).
                  {/if}
                </span>
              </div>
              <input
                type="checkbox"
                checked={chromeDevToolsEnabled}
                disabled={busy ||
                  testingServerId === (chromeDevToolsServer?.id ?? CHROME_DEVTOOLS_PRESET_ID) ||
                  snapshot.mcp_locked_by_tor}
                onchange={(e) => void toggleChromeDevTools(e.currentTarget.checked)}
              />
            </div>

            {#if !snapshot.mcp_locked_by_tor && !nodeRuntime.available && nodeRuntime.target_supported}
              <div class="runtime-callout">
                <div class="runtime-callout-text">
                  <strong>Node.js runtime not found</strong>
                  <span>
                    Install LUCID’s private portable Node.js v{nodeRuntime.managed_target_version} LTS
                    ({nodeRuntime.managed_codename}, SHA-256 verified, no admin required) to run Chrome DevTools and npx MCP servers.
                  </span>
                </div>
                <button
                  type="button"
                  class="primary small"
                  disabled={busy || nodeRuntimeBusy}
                  onclick={() => void installOrUpdateNodeRuntime(true)}
                >
                  {nodeRuntimeBusy
                    ? "Installing…"
                    : `Install Node.js v${nodeRuntime.managed_target_version} & Enable`}
                </button>
              </div>
            {:else if !snapshot.mcp_locked_by_tor && nodeRuntime.update_available && nodeRuntime.target_supported}
              <div class="runtime-callout update">
                <div class="runtime-callout-text">
                  <strong>Managed Node.js update available</strong>
                  <span>
                    Upgrade LUCID’s portable Node.js runtime from v{nodeRuntime.managed_installed_version}
                    to v{nodeRuntime.managed_target_version} LTS (SHA-256 verified).
                  </span>
                </div>
                <button
                  type="button"
                  class="primary small"
                  disabled={busy || nodeRuntimeBusy}
                  onclick={() => void installOrUpdateNodeRuntime(false)}
                >
                  {nodeRuntimeBusy ? "Updating…" : `Update to v${nodeRuntime.managed_target_version}`}
                </button>
              </div>
            {/if}

            {#if chromeDevToolsEnabled && chromeDevToolsServer}
              <div class="chrome-drawer">
                <div class="chrome-controls-row">
                  <div class="chrome-control-group">
                    <span class="chrome-control-label">Browser</span>
                    <div class="browser-picker-row">
                      <select
                        class="chrome-browser-select"
                        value={chromeBrowserSelectValue}
                        disabled={busy}
                        aria-label="Chromium browser executable"
                        onchange={(e) => void selectChromiumBrowser(e.currentTarget.value)}
                      >
                        {#if hasGoogleChrome || detectedBrowsers.length === 0}
                          <option value="">
                            {hasGoogleChrome ? "Default (Google Chrome)" : "Auto-detect Chromium"}
                          </option>
                        {/if}
                        {#each detectedBrowsers as b (b.id)}
                          <option value={b.executable_path}>{b.name}</option>
                        {/each}
                        <option value="__custom__">Custom browser binary…</option>
                      </select>
                      {#if chromeBrowserSelectValue === "__custom__"}
                        <button
                          type="button"
                          class="ghost small"
                          disabled={busy}
                          onclick={() => void browseCustomBrowserBinary()}
                        >
                          Browse…
                        </button>
                      {/if}
                    </div>
                  </div>

                  <div class="chrome-control-group">
                    <span class="chrome-control-label">Tools Level</span>
                    <div class="seg-group" role="group" aria-label="Chrome DevTools tool level">
                      <button
                        type="button"
                        class="seg-btn"
                        class:active={chromeLevel === "slim"}
                        disabled={busy || testingServerId === chromeDevToolsServer.id}
                        onclick={() => void setChromeLevel("slim")}
                      >
                        Slim (3)
                      </button>
                      <button
                        type="button"
                        class="seg-btn"
                        class:active={chromeLevel === "basic"}
                        disabled={busy || testingServerId === chromeDevToolsServer.id}
                        onclick={() => void setChromeLevel("basic")}
                      >
                        Basic (12)
                      </button>
                      <button
                        type="button"
                        class="seg-btn"
                        class:active={chromeLevel === "all"}
                        disabled={busy || testingServerId === chromeDevToolsServer.id}
                        onclick={() => void setChromeLevel("all")}
                      >
                        All ({chromeDevToolsTotalCount > 3 ? chromeDevToolsTotalCount : 33})
                      </button>
                      <button
                        type="button"
                        class="seg-btn"
                        class:active={chromeLevel === "custom"}
                        disabled={busy || testingServerId === chromeDevToolsServer.id}
                        onclick={() => void setChromeLevel("custom")}
                      >
                        Custom
                      </button>
                    </div>
                  </div>
                </div>

                {#if chromeBrowserSelectValue === "__custom__"}
                  <div class="chrome-inline-input-row">
                    <input
                      type="text"
                      class="chrome-tool-search mono"
                      placeholder="/Applications/Microsoft Edge.app/Contents/MacOS/Microsoft Edge"
                      bind:value={customBrowserPathDraft}
                      disabled={busy}
                    />
                    <button
                      type="button"
                      class="primary small"
                      disabled={busy || !customBrowserPathDraft.trim()}
                      onclick={() => void applyChromiumExecutable(customBrowserPathDraft)}
                    >
                      Apply
                    </button>
                  </div>
                {/if}

                <div class="chrome-controls-row">
                  <div class="chrome-control-group">
                    <span class="chrome-control-label">Session Mode</span>
                    <div class="seg-group" role="group" aria-label="Browser session mode">
                      <button
                        type="button"
                        class="seg-btn"
                        class:active={chromeBrowserMode === "visible"}
                        disabled={busy}
                        onclick={() => void setChromeBrowserMode("visible")}
                      >
                        Visible
                      </button>
                      <button
                        type="button"
                        class="seg-btn"
                        class:active={chromeBrowserMode === "persistent"}
                        disabled={busy}
                        onclick={() => void setChromeBrowserMode("persistent")}
                      >
                        Persistent
                      </button>
                      <button
                        type="button"
                        class="seg-btn"
                        class:active={chromeBrowserMode === "attach"}
                        disabled={busy}
                        onclick={() => void setChromeBrowserMode("attach")}
                      >
                        Attach
                      </button>
                      <button
                        type="button"
                        class="seg-btn"
                        class:active={chromeBrowserMode === "headless"}
                        disabled={busy}
                        onclick={() => void setChromeBrowserMode("headless")}
                      >
                        Headless
                      </button>
                    </div>
                  </div>

                  {#if chromeBrowserMode === "attach"}
                    <button
                      type="button"
                      class="ghost small"
                      disabled={busy || launchingBrowser}
                      onclick={() => void launchSelectedBrowser()}
                    >
                      {launchingBrowser ? "Launching…" : `Launch ${chromeBrowserDisplayName}`}
                    </button>
                  {/if}
                </div>

                {#if chromeBrowserMode === "attach" && (!chromeSupportsAutoConnect || Boolean(getArgFlagValue(chromeDevToolsServer.args, "--browserUrl")))}
                  <div class="chrome-inline-input-row">
                    <input
                      type="text"
                      class="chrome-tool-search mono"
                      placeholder={DEFAULT_CDP_URL}
                      bind:value={cdpUrlDraft}
                      disabled={busy}
                      aria-label="Loopback CDP endpoint URL"
                    />
                    <button
                      type="button"
                      class="primary small"
                      disabled={busy || !cdpUrlDraft.trim()}
                      onclick={() => void applyCdpEndpoint()}
                    >
                      Save URL
                    </button>
                  </div>
                {/if}

                <div class="chrome-mode-hint">
                  {#if chromeBrowserMode === "attach"}
                    {#if chromeSupportsAutoConnect && !getArgFlagValue(chromeDevToolsServer.args, "--browserUrl")}
                      Connects to your running Chrome via <code>chrome://inspect/#remote-debugging</code> (Chrome 144+), or click <strong>Launch {chromeBrowserDisplayName}</strong> to open a dedicated debuggable window automatically.
                    {:else}
                      Reuses any {chromeBrowserDisplayName} already listening on <code>{chromeCurrentCdpUrl}</code>, or auto-launches a dedicated logged-in window on macOS, Windows, and Linux if not running yet (zero terminal commands).
                    {/if}
                  {:else if chromeBrowserMode === "persistent"}
                    Opens a visible <strong>{chromeBrowserDisplayName}</strong> window using a dedicated LUCID profile so sites you sign into stay logged in across restarts without touching your personal browser profile.
                  {:else if chromeBrowserMode === "headless"}
                    Runs an isolated <strong>{chromeBrowserDisplayName}</strong> profile silently in the background with no window popup (not logged into your sites).
                  {:else}
                    Opens a visible isolated <strong>{chromeBrowserDisplayName}</strong> window so you can watch LUCID browse or sign into sites for this session. Wiped on disable or exit.
                  {/if}
                </div>

                {#if chromeLevel === "custom" && chromeDevToolsServer.discovered_tools.length > 0}
                  <div class="chrome-custom-picker">
                    <div class="chrome-custom-head">
                      <input
                        type="search"
                        class="chrome-tool-search"
                        placeholder="Filter Chrome DevTools tools…"
                        bind:value={chromeToolFilter}
                      />
                      <div class="chrome-custom-actions">
                        <button
                          type="button"
                          class="ghost small"
                          disabled={busy}
                          onclick={() => void setChromeCustomPreset("basic")}
                        >
                          Basic
                        </button>
                        <button
                          type="button"
                          class="ghost small"
                          disabled={busy}
                          onclick={() => void setChromeCustomPreset("all")}
                        >
                          All
                        </button>
                        <button
                          type="button"
                          class="ghost small"
                          disabled={busy}
                          onclick={() => void setChromeCustomPreset("none")}
                        >
                          None
                        </button>
                      </div>
                    </div>
                    <div class="chrome-custom-grid">
                      {#each chromeFilteredTools as tool (tool.name)}
                        <label
                          class="chrome-tool-row"
                          title={tool.description || tool.name}
                        >
                          <input
                            type="checkbox"
                            checked={tool.enabled}
                            disabled={busy}
                            onchange={() => void toggleMcpTool(chromeDevToolsServer, tool.name)}
                          />
                          <span class="mono truncate">{tool.name}</span>
                          {#if tool.annotations?.readOnlyHint}
                            <span class="tool-hint-badge">RO</span>
                          {:else if tool.annotations?.destructiveHint}
                            <span class="tool-hint-badge warn">Mutate</span>
                          {/if}
                        </label>
                      {/each}
                    </div>
                  </div>
                {/if}
              </div>
            {/if}
          </div>

          <div class="tool-card column">
            <div class="tool-row">
              <div class="tool-info">
                <div class="tool-title">
                  <strong>Local Folder Reader</strong>
                  <span class="mini-pill">Read-only</span>
                </div>
                <span class="tool-desc">
                  Only folders you explicitly pick below can be listed or read; symlink escapes are blocked.
                </span>
              </div>
              <input
                type="checkbox"
                checked={snapshot.state.builtins.local_files}
                disabled={busy || snapshot.state.builtins.allowed_folders.length === 0}
                onchange={(e) => saveBuiltins({ local_files: e.currentTarget.checked })}
              />
            </div>
            <div class="folder-chips">
              {#each snapshot.state.builtins.allowed_folders as folder}
                <span class="folder-chip">
                  <span class="mono truncate" title={folder}>{folder}</span>
                  <button
                    class="chip-x"
                    onclick={() => removeApprovedFolder(folder)}
                    disabled={busy}
                    aria-label={`Remove ${folder}`}
                  >
                    ×
                  </button>
                </span>
              {/each}
              <button class="ghost small" onclick={addApprovedFolder} disabled={busy}>
                + Pick Folder…
              </button>
            </div>
          </div>

          <label class="tool-card subtle">
            <div class="tool-info">
              <strong>Auto-approve Date &amp; Calculator</strong>
              <span class="tool-desc">
                Pure local tools run without asking. Other tools follow your approval choices below.
              </span>
            </div>
            <input
              type="checkbox"
              checked={snapshot.state.builtins.auto_approve_safe_tools}
              disabled={busy}
              onchange={(e) => saveBuiltins({ auto_approve_safe_tools: e.currentTarget.checked })}
            />
          </label>

          <div class="tool-card column subtle">
            <div class="tool-row">
              <div class="tool-info">
                <div class="tool-title">
                  <strong>Always-Allowed Tools</strong>
                  {#if alwaysAllowedList.length > 0}
                    <span class="mini-pill">{alwaysAllowedList.length} saved</span>
                  {/if}
                </div>
                <span class="tool-desc">
                  Tools you chose <strong>Always</strong> for run automatically across local and Trusted Circle chats.
                  Public Pool chats never run tools.
                </span>
              </div>
              {#if alwaysAllowedList.length > 0}
                <button
                  type="button"
                  class="ghost small"
                  disabled={busy}
                  onclick={() =>
                    saveToolApprovals(
                      { always_allowed_tools: [], always_allow_all_tools: false },
                      "Reset all saved tool approvals.",
                    )}
                >
                  Reset All
                </button>
              {/if}
            </div>

            {#if alwaysAllowedList.length > 0}
              <div class="folder-chips">
                {#each alwaysAllowedList as toolName (toolName)}
                  <span class="folder-chip">
                    <span title={toolName}>{toolDisplayName(toolName)}</span>
                    <button
                      type="button"
                      class="chip-x"
                      onclick={() =>
                        saveToolApprovals({ remove_always_allowed_tool: toolName })}
                      disabled={busy}
                      aria-label={`Revoke always-allow for ${toolDisplayName(toolName)}`}
                    >
                      ×
                    </button>
                  </span>
                {/each}
              </div>
            {:else}
              <span class="tool-desc">
                None yet. Click <strong>Always</strong> on a tool approval prompt in chat (or toggle above) to allow a tool across local and Trusted Circle chats.
              </span>
            {/if}
          </div>
        </div>
      {:else if tab === "skills"}
        <div class="section-bar">
          <span class="tool-desc">
            Toggle skills on for every message, or type <code>/trigger</code> at the start of any prompt.
          </span>
          <div class="bar-actions">
            <button class="ghost small" onclick={importSkillMd} disabled={busy}>
              Import SKILL.md…
            </button>
            <button class="primary small" onclick={startNewSkill} disabled={busy}>
              + New Skill
            </button>
          </div>
        </div>

        {#if editingSkill}
          <div class="editor-card">
            <div class="editor-grid">
              <label>
                <span>Name</span>
                <input bind:value={editingSkill.name} placeholder="e.g. Code Reviewer" />
              </label>
              <label>
                <span>Slash trigger</span>
                <input bind:value={editingSkill.trigger} placeholder="e.g. review" />
              </label>
            </div>
            <label>
              <span>Short description</span>
              <input bind:value={editingSkill.description} placeholder="What this skill does" />
            </label>
            <label>
              <span>Instructions</span>
              <textarea
                rows="4"
                bind:value={editingSkill.instructions}
                placeholder="System instructions applied when this skill is active…"
              ></textarea>
            </label>
            <div class="editor-actions">
              <button class="ghost small" onclick={() => (editingSkill = null)}>Cancel</button>
              <button class="primary small" onclick={submitSkill} disabled={busy}>Save Skill</button>
            </div>
          </div>
        {/if}

        <div class="card-list">
          {#each snapshot.state.skills as skill (skill.id)}
            <div class="tool-card">
              <div class="tool-info">
                <div class="tool-title">
                  <strong>{skill.name}</strong>
                  <span class="mini-pill mono">/{skill.trigger}</span>
                </div>
                {#if skill.description}
                  <span class="tool-desc">{skill.description}</span>
                {/if}
              </div>
              <div class="card-controls">
                <button
                  class="ghost small"
                  onclick={() => (editingSkill = { ...skill })}
                  disabled={busy}
                >
                  Edit
                </button>
                <button class="ghost small" onclick={() => removeSkill(skill.id)} disabled={busy}>
                  Delete
                </button>
                <input
                  type="checkbox"
                  checked={skill.enabled}
                  disabled={busy}
                  onchange={() => toggleSkill(skill)}
                />
              </div>
            </div>
          {/each}
        </div>
      {:else}
        {#if snapshot.mcp_locked_by_tor}
          <div class="hub-banner tor">
            External MCP connections, OAuth sign-in and token refresh are disabled in Tor / TailsOS
            mode to prevent proxy bypass. Use Built-In Tools (Tor DuckDuckGo .onion Search &amp;
            Web Fetch) instead.
          </div>
        {/if}

        <div class="section-bar">
          <span class="tool-desc">
            MCP 2026-07-28 engine (local stdio &amp; Streamable HTTP, automatic fallback to legacy MCP servers).
          </span>
          <div class="bar-actions">
            {#if !hasTavilyMcp}
              <button
                class="ghost small"
                onclick={() => void addTavilyMcpPreset()}
                disabled={busy || snapshot.mcp_locked_by_tor}
                title="Add Tavily remote MCP (Search, Extract, Crawl, Map, Research) via OAuth or API key"
              >
                + Tavily MCP
              </button>
            {/if}
            <button
              class="ghost small"
              onclick={scanExternalMcp}
              disabled={busy || snapshot.mcp_locked_by_tor}
            >
              Import from Apps
            </button>
            <button
              class="primary small"
              onclick={startNewMcpServer}
              disabled={busy || snapshot.mcp_locked_by_tor}
            >
              + Add Server
            </button>
          </div>
        </div>

        {#if !snapshot.mcp_locked_by_tor}
          <div class="runtime-bar" class:update={nodeRuntime.update_available} class:missing={!nodeRuntime.available}>
            <div class="runtime-callout-text">
              {#if nodeRuntime.source === "managed"}
                <strong>
                  Managed Node.js v{nodeRuntime.managed_installed_version ?? nodeRuntime.managed_target_version} LTS
                </strong>
                <span>
                  {#if nodeRuntime.update_available}
                    Update available: v{nodeRuntime.managed_target_version} LTS ({nodeRuntime.managed_codename}) · SHA-256 verified
                  {:else}
                    Private portable runtime ({nodeRuntime.managed_codename} · LTS through {nodeRuntime.managed_eol}) · SHA-256 verified
                  {/if}
                </span>
              {:else if nodeRuntime.source === "system"}
                <strong>System Node.js detected</strong>
                <span>
                  Using installed npx for stdio MCP servers.
                </span>
              {:else}
                <strong>Node.js runtime not found</strong>
                <span>
                  Install LUCID’s private portable Node.js v{nodeRuntime.managed_target_version} LTS (SHA-256 verified, no admin required) to run npx MCP servers.
                </span>
              {/if}
            </div>
            <div class="bar-actions">
              {#if !nodeRuntime.available && nodeRuntime.target_supported}
                <button
                  type="button"
                  class="primary small"
                  disabled={busy || nodeRuntimeBusy}
                  onclick={() => void installOrUpdateNodeRuntime(false)}
                >
                  {nodeRuntimeBusy ? "Installing…" : `Install Node.js v${nodeRuntime.managed_target_version}`}
                </button>
              {:else if nodeRuntime.source === "managed"}
                {#if nodeRuntime.update_available && nodeRuntime.target_supported}
                  <button
                    type="button"
                    class="primary small"
                    disabled={busy || nodeRuntimeBusy}
                    onclick={() => void installOrUpdateNodeRuntime(false)}
                  >
                    {nodeRuntimeBusy ? "Updating…" : `Update to v${nodeRuntime.managed_target_version}`}
                  </button>
                {/if}
                <button
                  type="button"
                  class="ghost small"
                  disabled={busy || nodeRuntimeBusy}
                  onclick={() => void removeManagedNodeRuntime()}
                >
                  Remove
                </button>
              {/if}
            </div>
          </div>
        {/if}

        {#if discoveredExternal && discoveredExternal.length > 0}
          <div class="editor-card">
            <div class="tool-title">
              <strong>Detected MCP Servers on This Device</strong>
              <button class="ghost small" onclick={() => (discoveredExternal = null)}>Hide</button>
            </div>
            <div class="card-list">
              {#each discoveredExternal as cand}
                <div class="tool-card subtle">
                  <div class="tool-info">
                    <div class="tool-title">
                      <strong>{cand.name}</strong>
                      <span class="mini-pill">{cand.source_app}</span>
                      <span class="mini-pill">{cand.transport === "http" ? "HTTP" : "Stdio"}</span>
                    </div>
                    <span class="tool-desc mono">
                      {#if cand.transport === "http"}
                        {cand.url}
                      {:else}
                        {cand.command} {cand.args.join(" ")}
                      {/if}
                    </span>
                  </div>
                  <button class="primary small" onclick={() => importExternalMcp(cand)} disabled={busy}>
                    Import
                  </button>
                </div>
              {/each}
            </div>
          </div>
        {/if}

        {#if editingServer}
          <div class="editor-card">
            <div class="editor-grid">
              <label>
                <span>Server Name</span>
                <input bind:value={editingServer.name} placeholder="e.g. GitHub or Filesystem" />
              </label>
              <div class="chrome-control-group">
                <span class="chrome-control-label">Transport</span>
                <div class="seg-group" role="group" aria-label="MCP transport">
                  <button
                    type="button"
                    class="seg-btn"
                    class:active={editingServer.transport === "stdio"}
                    onclick={() => {
                      if (editingServer) editingServer.transport = "stdio";
                    }}
                  >
                    Stdio (Local)
                  </button>
                  <button
                    type="button"
                    class="seg-btn"
                    class:active={editingServer.transport === "http"}
                    onclick={() => {
                      if (editingServer) editingServer.transport = "http";
                    }}
                  >
                    Streamable HTTP
                  </button>
                </div>
              </div>
            </div>

            {#if editingServer.transport === "http"}
              <label>
                <span>Streamable HTTP Endpoint URL</span>
                <input
                  bind:value={editingServer.url}
                  placeholder="https://mcp.example.com/mcp"
                />
              </label>
              <label>
                <span>OAuth Client ID (optional)</span>
                <input
                  bind:value={editingServer.oauthClientId}
                  placeholder="Leave blank for automatic registration"
                  autocomplete="off"
                  spellcheck="false"
                />
                <span class="tool-desc">Use the public ID supplied by your provider. Never enter a client secret.</span>
              </label>
              <label>
                <span>HTTP Headers (optional, Header-Name: value per line)</span>
                <textarea
                  rows="3"
                  bind:value={editingServer.headersLines}
                  placeholder="Authorization: Bearer ..."
                ></textarea>
                {#if editingServer.headersLines.includes(REDACTED_SECRET_PLACEHOLDER)}
                  <span class="tool-desc">{SAVED_SECRET_HINT}</span>
                {/if}
              </label>
            {:else}
              <label>
                <span>Command</span>
                <input bind:value={editingServer.command} placeholder="e.g. npx, uvx, or binary path" />
              </label>
              <label>
                <span>Arguments</span>
                <input
                  bind:value={editingServer.argsText}
                  placeholder="e.g. -y @modelcontextprotocol/server-filesystem /path/to/folder"
                />
              </label>
              <label>
                <span>Environment Variables (optional, KEY=VALUE per line)</span>
                <textarea
                  rows="3"
                  bind:value={editingServer.envLines}
                  placeholder="GITHUB_TOKEN=..."
                ></textarea>
                {#if editingServer.envLines.includes(REDACTED_SECRET_PLACEHOLDER)}
                  <span class="tool-desc">{SAVED_SECRET_HINT}</span>
                {/if}
              </label>
            {/if}
            <div class="editor-actions">
              <button class="ghost small" onclick={() => (editingServer = null)}>Cancel</button>
              <button class="primary small" onclick={submitMcpServer} disabled={busy}>Save Server</button>
            </div>
          </div>
        {/if}

        <div class="card-list">
          {#each snapshot.state.mcp_servers as server (server.id)}
            {@const contextCounts = formatMcpCatalogCounts(server)}
            <div class="tool-card column">
              <div class="tool-row">
                <div class="tool-info">
                  <div class="tool-title">
                    <strong>{server.name}</strong>
                    <span class="mini-pill">{server.transport === "http" ? "HTTP" : "Stdio"}</span>
                    {#if server.protocol_version}
                      <span class="mini-pill">MCP {server.protocol_version}</span>
                    {/if}
                    {#if server.last_status}
                      <span class="mini-pill">{server.last_status}</span>
                    {/if}
                    {#if contextCounts}
                      <span
                        class="mini-pill"
                        title="Found at the last Test & Discover. Attach them from the chat composer, or type / for prompts."
                      >
                        {contextCounts}
                      </span>
                    {/if}
                  </div>
                  <span class="tool-desc mono">
                    {#if server.transport === "http"}
                      {server.url}
                    {:else}
                      {server.command} {server.args.join(" ")}
                    {/if}
                  </span>
                </div>
                <div class="card-controls">
                  <button
                    class="ghost small"
                    onclick={() => testMcpServer(server.id)}
                    disabled={busy || testingServerId === server.id || snapshot.mcp_locked_by_tor}
                  >
                    {testingServerId === server.id ? "Testing…" : "Test & Discover"}
                  </button>
                  <button class="ghost small" onclick={() => startEditMcpServer(server)} disabled={busy}>
                    Edit
                  </button>
                  <button class="ghost small" onclick={() => removeMcpServer(server.id)} disabled={busy}>
                    Delete
                  </button>
                  <input
                    type="checkbox"
                    checked={server.enabled}
                    disabled={busy || snapshot.mcp_locked_by_tor}
                    onchange={() => toggleMcpServer(server)}
                  />
                </div>
              </div>

              {#if server.transport === "http"}
                {@const signingIn = signingInServerId === server.id}
                {@const manualAuth = Object.keys(server.headers ?? {}).some((key) =>
                  /^(authorization|host)$/i.test(key.trim()),
                )}
                <div class="tool-row oauth-row">
                  <div class="tool-info">
                    <div class="tool-title" role="status">
                      <span class="mini-pill" class:connected={server.oauth_connected}>
                        OAuth · {server.oauth_store_unreadable ? "Store unreadable" : signingIn ? "Waiting for browser" : server.oauth_connected
                          ? "Connected" : server.oauth_requires_auth ? "Sign-in required" : "Not connected"}
                      </span>
                    </div>
                    {#if server.oauth_store_unreadable}
                      <span class="tool-desc">Reset moves the unreadable file aside and clears discovery for all HTTP MCP servers. You’ll need to sign in again and rediscover their tools.</span>
                    {:else if signingIn}
                      <span class="tool-desc">Complete sign-in in your browser.</span>
                    {:else if server.oauth_connected && server.oauth_scope}
                      <span class="tool-desc">Granted scopes · {server.oauth_scope}</span>
                    {:else if manualAuth}
                      <span class="tool-desc">Remove custom Authorization or Host headers to sign in with OAuth.</span>
                    {/if}
                  </div>
                  <button
                    type="button"
                    class="ghost small"
                    onclick={() => toggleMcpOAuth(server)}
                    disabled={busy || testingServerId === server.id ||
                      (!server.oauth_store_unreadable && !server.oauth_connected && (snapshot.mcp_locked_by_tor || manualAuth))}
                  >
                    {server.oauth_store_unreadable ? "Reset OAuth store" : server.oauth_connected ? "Disconnect" : signingIn ? "Signing in…" : "Sign in"}
                  </button>
                </div>
              {/if}

              {#if server.discovered_tools.length > 0}
                <div class="mcp-tool-list">
                  {#each server.discovered_tools as tool (tool.name)}
                    <label class="mcp-tool-chip">
                      <input
                        type="checkbox"
                        checked={tool.enabled}
                        disabled={busy || !server.enabled}
                        onchange={() => toggleMcpTool(server, tool.name)}
                      />
                      <span class="mono">{tool.name}</span>
                    </label>
                  {/each}
                </div>
              {/if}
            </div>
          {:else}
            <p class="empty-msg">
              No MCP servers connected yet. Click <strong>+ Add Server</strong> or
              <strong>Import from Apps</strong> above.
            </p>
          {/each}
        </div>
      {/if}
    </div>
  </div>
</div>

<style>
  .hub-backdrop {
    position: fixed;
    inset: 0;
    z-index: 60;
    background: rgba(0, 0, 0, 0.45);
    backdrop-filter: blur(4px);
    display: flex;
    align-items: center;
    justify-content: center;
    padding: 20px;
  }

  .hub-sheet {
    width: min(760px, 100%);
    max-height: min(86vh, 720px);
    display: flex;
    flex-direction: column;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    border-radius: 16px;
    box-shadow: 0 24px 64px rgba(0, 0, 0, 0.35);
    overflow: hidden;
  }

  .hub-header {
    display: flex;
    align-items: flex-start;
    justify-content: space-between;
    gap: 16px;
    padding: 20px 20px 16px 24px;
    border-bottom: 1px solid var(--border);
  }

  .hub-header h3 {
    margin: 0;
    font-size: 18px;
    line-height: 1.3;
  }

  .hub-sub {
    margin: 4px 0 0;
    font-size: 12.5px;
    line-height: 1.45;
    color: var(--text-secondary);
  }

  .hub-close-btn {
    width: 30px;
    height: 30px;
    margin-top: -3px;
    margin-right: -2px;
    padding: 0;
    border-radius: 999px;
    display: inline-flex;
    align-items: center;
    justify-content: center;
    color: var(--text-secondary);
    flex-shrink: 0;
    transition: background 0.12s ease, color 0.12s ease;
  }

  .hub-close-btn:hover:not(:disabled) {
    color: var(--text);
    background: var(--bg-subtle);
  }

  .hub-close-btn svg {
    width: 15px;
    height: 15px;
    display: block;
  }

  .hub-tabs {
    display: flex;
    gap: 6px;
    padding: 10px 18px;
    border-bottom: 1px solid var(--border);
    background: var(--bg-subtle);
  }

  .hub-tab {
    padding: 6px 12px;
    font-size: 12.5px;
    font-weight: 600;
    border-radius: 8px;
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-secondary);
    cursor: pointer;
  }

  .hub-tab.active {
    color: var(--text);
    background: var(--bg-elevated);
    border-color: var(--border);
  }

  .hub-banner {
    margin: 10px 18px 0;
    padding: 8px 12px;
    border-radius: 9px;
    font-size: 12.5px;
  }

  .hub-banner.error {
    background: rgba(220, 38, 38, 0.12);
    color: var(--red);
    border: 1px solid rgba(220, 38, 38, 0.3);
  }

  .hub-banner.ok {
    background: rgba(40, 167, 69, 0.12);
    color: var(--green);
    border: 1px solid rgba(40, 167, 69, 0.3);
  }

  .hub-banner.tor {
    background: var(--pop-tor-bg);
    color: var(--pop-tor-text);
    border: 1px solid var(--pop-tor-border);
    margin: 0 0 12px;
  }

  .hub-body {
    flex: 1;
    overflow-y: auto;
    padding: 14px 18px 18px;
  }

  .section-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    margin-bottom: 12px;
    flex-wrap: wrap;
  }

  .bar-actions,
  .card-controls,
  .editor-actions {
    display: flex;
    align-items: center;
    gap: 6px;
    flex-shrink: 0;
  }

  .editor-actions {
    justify-content: flex-end;
    margin-top: 8px;
  }

  .card-list {
    display: flex;
    flex-direction: column;
    gap: 8px;
  }

  .tool-card {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 11px 13px;
    border: 1px solid var(--border);
    border-radius: 11px;
    background: var(--bg-subtle);
  }

  .tool-card.column {
    flex-direction: column;
    align-items: stretch;
  }

  .tool-card.subtle {
    background: transparent;
  }

  .tool-row {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
  }

  .tool-sub-toggle {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 10px;
    margin-top: 2px;
    padding-top: 8px;
    border-top: 1px solid var(--border);
    font-size: 12px;
    color: var(--text-secondary);
    cursor: pointer;
  }

  .tool-info {
    display: flex;
    flex-direction: column;
    gap: 3px;
    min-width: 0;
  }

  .tool-title {
    display: flex;
    align-items: center;
    gap: 7px;
    flex-wrap: wrap;
    font-size: 13.5px;
  }

  .tool-desc {
    font-size: 12px;
    color: var(--text-secondary);
    overflow-wrap: anywhere;
  }

  .mini-pill {
    padding: 1px 7px;
    border-radius: 999px;
    font-size: 10.5px;
    font-weight: 600;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    color: var(--text-secondary);
  }

  .mini-pill.tor {
    background: var(--pop-tor-bg);
    border-color: var(--pop-tor-border);
    color: var(--pop-tor-text);
  }

  .oauth-row {
    border-top: 1px solid var(--border);
    padding-top: 8px;
  }

  .oauth-row button {
    flex-shrink: 0;
  }

  .mini-pill.connected {
    color: var(--green);
  }

  .folder-chips,
  .mcp-tool-list {
    display: flex;
    flex-wrap: wrap;
    gap: 6px;
    margin-top: 4px;
  }

  .folder-chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    max-width: 100%;
    padding: 3px 8px;
    border-radius: 8px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    font-size: 11.5px;
  }

  .chip-x {
    border: 0;
    background: transparent;
    color: var(--text-secondary);
    cursor: pointer;
    padding: 0 2px;
    font-size: 14px;
  }

  .mcp-tool-chip {
    display: inline-flex;
    align-items: center;
    gap: 5px;
    padding: 3px 8px;
    border-radius: 8px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
    font-size: 11.5px;
    cursor: pointer;
  }

  .editor-card {
    display: flex;
    flex-direction: column;
    gap: 9px;
    padding: 13px;
    margin-bottom: 12px;
    border: 1px solid var(--border);
    border-radius: 11px;
    background: var(--bg-subtle);
  }

  .editor-grid {
    display: grid;
    grid-template-columns: 1fr 1fr;
    gap: 10px;
  }

  .editor-card label {
    display: flex;
    flex-direction: column;
    gap: 4px;
    font-size: 12px;
    color: var(--text-secondary);
  }

  .small {
    padding: 4px 9px;
    font-size: 12px;
  }

  .mono {
    font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
  }

  .truncate {
    overflow: hidden;
    text-overflow: ellipsis;
    white-space: nowrap;
  }

  .empty-msg {
    text-align: center;
    padding: 24px 12px;
    color: var(--text-secondary);
    font-size: 13px;
  }

  input[type="checkbox"] {
    width: auto;
    cursor: pointer;
  }

  .prompt-panel {
    display: flex;
    flex-direction: column;
    gap: 14px;
  }

  .prompt-grounding-card {
    padding: 12px 14px;
    border-radius: 11px;
    border: 1px solid var(--border);
    background: var(--bg-subtle);
    display: flex;
    flex-direction: column;
    gap: 6px;
  }

  .prompt-note {
    margin: 0;
    font-size: 12.5px;
    line-height: 1.55;
    color: var(--text-secondary);
  }

  .prompt-note code {
    font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
    font-size: 11.5px;
    padding: 1px 4px;
    border-radius: 4px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
  }

  .prompt-editor-label {
    display: flex;
    flex-direction: column;
    gap: 7px;
  }

  .prompt-editor-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    font-size: 13px;
  }

  .prompt-counter {
    font-size: 11.5px;
    color: var(--text-secondary);
    font-variant-numeric: tabular-nums;
  }

  .prompt-textarea {
    width: 100%;
    padding: 10px 12px;
    border-radius: 10px;
    border: 1px solid var(--border);
    background: var(--bg);
    color: var(--text);
    font: inherit;
    font-size: 13px;
    line-height: 1.55;
    resize: vertical;
  }

  .prompt-textarea:focus {
    outline: none;
    border-color: var(--accent);
  }

  .prompt-actions {
    display: flex;
    align-items: center;
    gap: 8px;
  }

  .chrome-drawer {
    display: flex;
    flex-direction: column;
    gap: 10px;
    padding-top: 10px;
    margin-top: 4px;
    border-top: 1px solid var(--border);
  }

  .chrome-controls-row {
    display: flex;
    align-items: flex-end;
    justify-content: space-between;
    gap: 12px;
    flex-wrap: wrap;
  }

  .chrome-control-group {
    display: flex;
    flex-direction: column;
    gap: 4px;
  }

  .chrome-control-label {
    font-size: 11px;
    font-weight: 600;
    color: var(--text-secondary);
    text-transform: uppercase;
    letter-spacing: 0.03em;
  }

  .browser-picker-row,
  .chrome-inline-input-row {
    display: flex;
    align-items: center;
    gap: 6px;
  }

  .chrome-browser-select {
    padding: 5px 9px;
    border-radius: 8px;
    border: 1px solid var(--border);
    background: var(--bg);
    color: var(--text);
    font-size: 12px;
    font-weight: 600;
    cursor: pointer;
    min-width: 175px;
  }

  .seg-group {
    display: inline-flex;
    align-items: center;
    padding: 2px;
    border-radius: 8px;
    background: var(--bg);
    border: 1px solid var(--border);
    gap: 2px;
  }

  .seg-btn {
    border: 1px solid transparent;
    background: transparent;
    color: var(--text-secondary);
    padding: 4px 9px;
    border-radius: 6px;
    font-size: 11.5px;
    font-weight: 600;
    cursor: pointer;
    transition: background 0.12s ease, color 0.12s ease;
  }

  .seg-btn:hover:not(:disabled) {
    color: var(--text);
  }

  .seg-btn.active {
    background: var(--bg-elevated);
    border-color: var(--border);
    color: var(--text);
  }

  .chrome-mode-hint {
    font-size: 11.5px;
    line-height: 1.45;
    color: var(--text-secondary);
  }

  .chrome-mode-hint code {
    font-family: ui-monospace, "SF Mono", Menlo, Consolas, monospace;
    font-size: 11px;
    padding: 1px 4px;
    border-radius: 4px;
    background: var(--bg-elevated);
    border: 1px solid var(--border);
  }

  .chrome-custom-picker {
    display: flex;
    flex-direction: column;
    gap: 8px;
    padding: 9px;
    border-radius: 9px;
    background: var(--bg);
    border: 1px solid var(--border);
  }

  .chrome-custom-head {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 8px;
    flex-wrap: wrap;
  }

  .chrome-tool-search {
    flex: 1;
    min-width: 160px;
    padding: 5px 9px;
    font-size: 12px;
    border-radius: 7px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    color: var(--text);
  }

  .chrome-custom-actions {
    display: flex;
    align-items: center;
    gap: 4px;
  }

  .chrome-custom-grid {
    display: grid;
    grid-template-columns: repeat(auto-fill, minmax(175px, 1fr));
    gap: 5px;
    max-height: 196px;
    overflow-y: auto;
    padding-right: 2px;
  }

  .chrome-tool-row {
    display: flex;
    align-items: center;
    gap: 6px;
    padding: 4px 7px;
    border-radius: 7px;
    border: 1px solid var(--border);
    background: var(--bg-elevated);
    font-size: 11.5px;
    cursor: pointer;
    min-width: 0;
  }

  .tool-hint-badge {
    margin-left: auto;
    padding: 0 5px;
    border-radius: 999px;
    font-size: 9.5px;
    font-weight: 600;
    background: var(--bg-subtle);
    border: 1px solid var(--border);
    color: var(--text-secondary);
    flex-shrink: 0;
  }

  .tool-hint-badge.warn {
    color: var(--red);
    border-color: rgba(220, 38, 38, 0.3);
  }

  .runtime-callout,
  .runtime-bar {
    display: flex;
    align-items: center;
    justify-content: space-between;
    gap: 12px;
    padding: 9px 11px;
    border-radius: 9px;
    border: 1px solid var(--border);
    background: var(--bg-subtle);
    flex-wrap: wrap;
  }

  .runtime-callout {
    margin-top: 6px;
  }

  .runtime-callout.update,
  .runtime-bar.update,
  .runtime-bar.missing {
    border-color: rgba(217, 119, 6, 0.35);
    background: rgba(217, 119, 6, 0.08);
  }

  .runtime-callout-text {
    display: flex;
    flex-direction: column;
    gap: 2px;
    min-width: 0;
    flex: 1 1 240px;
  }

  .runtime-callout-text strong {
    font-size: 12px;
    font-weight: 600;
    color: var(--text);
  }

  .runtime-callout-text span {
    font-size: 11.5px;
    color: var(--text-secondary);
    line-height: 1.4;
  }
</style>
